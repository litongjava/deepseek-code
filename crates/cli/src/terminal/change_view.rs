//! Trusted style tags; file text cannot supply terminal escapes.
use serde_json::Value;
use unicode_width::UnicodeWidthStr;
#[derive(Clone, Copy, Debug)]
pub enum Style {
    TerminalDefault,
    /// Subsequent logical lines of a shell header, including empty script lines.
    CommandContinuation,
    Body,
    TranscriptBody,
    DiffContext,
    Muted,
    Success,
    Failure,
    /// Tool name in a call header (blue).
    ToolName,
    /// A completed todo: muted and struck through.
    Done,
    Current,
    /// In-progress todo on the terminal's own background.
    CurrentTodo,
    Removed,
    Added,
    RemovedWord,
    AddedWord,
    RemovedGutter,
    AddedGutter,
    TranscriptGutter { added: bool },
}
#[derive(Clone, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
    syntax: Option<Syntax>,
    compaction_rule: Option<crate::compaction::CompactionKind>,
}
#[derive(Clone, Debug)]
pub struct Line(pub Vec<Span>);
fn span(text: impl Into<String>, style: Style) -> Span {
    Span {
        text: text.into(),
        style,
        syntax: None,
        compaction_rule: None,
    }
}
#[derive(Clone, Copy, Debug)]
enum Syntax {
    Keyword,
    Type,
    Function,
    Number,
    String,
}
fn syntax_code(syntax: Syntax) -> &'static str {
    match syntax {
        Syntax::Keyword => "38;2;249;38;114",
        Syntax::Type => "38;2;102;217;239",
        Syntax::Function => "38;2;166;226;46",
        Syntax::Number => "38;2;190;132;255",
        Syntax::String => "38;2;230;219;116",
    }
}
fn painted(
    text: &str,
    base: Style,
    word: Style,
    changed: Option<(usize, usize)>,
    syntax: bool,
) -> Vec<Span> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < text.len() {
        let start = index;
        let ch = text[index..].chars().next().unwrap();
        index += ch.len_utf8();
        let category = if syntax && matches!(ch, '\'' | '"' | '`') {
            let mut escaped = false;
            while index < text.len() {
                let next = text[index..].chars().next().unwrap();
                index += next.len_utf8();
                if next == ch && !escaped {
                    break;
                }
                if next == '\\' {
                    escaped = !escaped;
                } else {
                    escaped = false;
                }
            }
            Some(Syntax::String)
        } else if syntax && ch.is_ascii_digit() {
            while index < text.len() && text.as_bytes()[index].is_ascii_alphanumeric() {
                index += 1;
            }
            Some(Syntax::Number)
        } else if syntax && (ch.is_alphabetic() || ch == '_') {
            while index < text.len() {
                let next = text[index..].chars().next().unwrap();
                if !(next.is_alphanumeric() || next == '_') {
                    break;
                }
                index += next.len_utf8();
            }
            let token = &text[start..index];
            if [
                "export", "function", "return", "const", "let", "var", "if", "else", "import",
                "from", "async", "await", "fn", "pub", "use", "mod", "impl", "struct", "enum",
                "match", "mut", "for", "while", "break", "continue", "class", "new", "throw",
                "try", "catch",
            ]
            .contains(&token)
            {
                Some(Syntax::Keyword)
            } else if [
                "number",
                "string",
                "boolean",
                "void",
                "null",
                "undefined",
                "true",
                "false",
                "bool",
                "str",
                "String",
                "usize",
                "u8",
                "u16",
                "u32",
                "u64",
                "i8",
                "i16",
                "i32",
                "i64",
                "f32",
                "f64",
                "Self",
            ]
            .contains(&token)
            {
                Some(Syntax::Type)
            } else if text[index..].trim_start().starts_with('(') {
                Some(Syntax::Function)
            } else {
                None
            }
        } else {
            None
        };
        let mut boundaries = vec![start, index];
        if let Some((a, b)) = changed {
            if a > start && a < index {
                boundaries.push(a);
            }
            if b > start && b < index {
                boundaries.push(b);
            }
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        for pair in boundaries.windows(2) {
            let active = changed.is_some_and(|(a, b)| pair[0] >= a && pair[0] < b);
            let mut segment = span(&text[pair[0]..pair[1]], if active { word } else { base });
            segment.syntax = category;
            result.push(segment);
        }
    }
    result
}
fn gutter_foreground(added: bool, theme: u8) -> &'static str {
    let style = if added {
        Style::AddedGutter
    } else {
        Style::RemovedGutter
    };
    let code = codes(style, theme);
    code.split_once(";48;").map_or(code, |(fg, _)| fg)
}
fn codes(style: Style, theme: u8) -> &'static str {
    if theme >= 4 {
        return match style {
            Style::TranscriptGutter { added } => gutter_foreground(added, theme),
            Style::TerminalDefault | Style::CommandContinuation => "0;39;49",
            Style::Body | Style::TranscriptBody | Style::DiffContext => "39",
            Style::Muted => "90",
            Style::Success => "32",
            Style::Failure => "31",
            Style::ToolName => "34",
            Style::Done => "90;9",
            Style::Current | Style::CurrentTodo => "1",
            Style::Removed | Style::RemovedGutter => "31",
            Style::Added | Style::AddedGutter => "32",
            Style::RemovedWord => "31;47",
            Style::AddedWord => "32;47",
        };
    }
    if theme == 2 {
        match style {
            Style::Added => return "38;2;248;248;242;48;2;0;25;62",
            Style::AddedWord => return "38;2;248;248;242;48;2;0;45;95",
            Style::AddedGutter => return "38;2;80;160;255;48;2;0;25;62",
            _ => {}
        }
    }
    if theme == 3 {
        match style {
            Style::Added => return "38;2;32;32;32;48;2;220;235;255",
            Style::AddedWord => return "38;2;32;32;32;48;2;170;205;245",
            Style::AddedGutter => return "38;2;24;70;150;48;2;220;235;255",
            _ => {}
        }
    }
    if theme % 2 == 1 {
        return match style {
            Style::TranscriptGutter { added } => gutter_foreground(added, theme),
            Style::TerminalDefault | Style::CommandContinuation => "0;39;49",
            Style::Body | Style::TranscriptBody | Style::DiffContext => "38;2;32;32;32",
            Style::Muted => "38;2;102;102;102",
            Style::Success => "38;2;32;128;64",
            Style::Failure => "38;2;176;32;32",
            Style::ToolName => "38;2;24;90;188",
            Style::Done => "38;2;102;102;102;9",
            Style::CurrentTodo => "39;1",
            Style::Current => "38;2;32;32;32;1",
            Style::Removed => "38;2;32;32;32;48;2;255;224;224",
            Style::Added => "38;2;32;32;32;48;2;220;245;220",
            Style::RemovedWord => "38;2;32;32;32;48;2;255;180;180",
            Style::AddedWord => "38;2;32;32;32;48;2;170;225;170",
            Style::RemovedGutter => "38;2;160;32;32;48;2;255;224;224",
            Style::AddedGutter => "38;2;24;120;24;48;2;220;245;220",
        };
    }
    match style {
        Style::TranscriptGutter { added } => gutter_foreground(added, theme),
        Style::TerminalDefault | Style::CommandContinuation => "0;39;49",
        Style::TranscriptBody if super::presentation::current().e_ink => "39",
        Style::Body | Style::TranscriptBody | Style::DiffContext => "38;2;248;248;242",
        Style::Muted => "38;2;153;153;153",
        Style::Success => "38;2;78;186;101",
        Style::Failure => "38;2;255;107;128",
        Style::ToolName if super::presentation::current().e_ink => "34",
        Style::ToolName => "38;2;96;165;250",
        Style::Done => "38;2;153;153;153;9",
        Style::CurrentTodo => "39;1",
        Style::Current => "38;2;248;248;242;1",
        Style::Removed => "38;2;248;248;242;48;2;61;1;0",
        Style::Added => "38;2;248;248;242;48;2;2;40;0",
        Style::RemovedWord => "38;2;248;248;242;48;2;92;2;0",
        Style::AddedWord => "38;2;248;248;242;48;2;4;71;0",
        Style::RemovedGutter => "38;2;220;90;90;48;2;61;1;0",
        Style::AddedGutter => "38;2;80;200;80;48;2;2;40;0",
    }
}
pub fn render(line: &Line, width: usize, color: bool) -> String {
    render_with_theme(line, width, color, super::style::theme_variant())
}

pub(super) fn render_with_theme(line: &Line, width: usize, color: bool, theme: u8) -> String {
    let mut result = String::new();
    let mut cells = 0;
    let tool_load = super::tool_view::is_tool_load_header(line);
    let hint = disclosure_hint(line);
    let e_ink = super::presentation::current().e_ink;
    for (index, segment) in line.0.iter().enumerate() {
        let is_hint = hint.is_some() && index + 1 == line.0.len();
        let printable: String = segment
            .text
            .chars()
            .filter(|ch| {
                !ch.is_control() && !matches!(*ch,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            })
            .collect();
        let mut remaining = width.saturating_sub(cells);
        let mut printable = printable.as_str();
        if !is_hint && !(index == 0 && strip_call_marker(&segment.text) == Some("")) {
            remaining = remaining.saturating_sub(hint.map_or(0, UnicodeWidthStr::width));
        } else if cells == 0 {
            printable = printable.trim_start();
        }
        let fitted = if tool_load && printable.starts_with('(') {
            super::tool_view::fit_tool_load_label(
                &format!("ToolLoad{printable}"),
                remaining + "ToolLoad".len(),
            )
            .and_then(|s| s.strip_prefix("ToolLoad").map(str::to_owned))
        } else if tool_load {
            super::tool_view::fit_tool_load_label(printable, remaining)
        } else if hint.is_some() && !is_hint && printable.width() > remaining {
            let ending = if printable.ends_with(')') {
                "...)"
            } else {
                "..."
            };
            (remaining >= ending.len()).then(|| {
                let prefix = super::input::editor::clip_cells(printable, remaining - ending.len());
                format!("{prefix}{ending}")
            })
        } else {
            None
        };
        let text = fitted
            .as_deref()
            .unwrap_or_else(|| super::input::editor::clip_cells(printable, remaining));
        cells += text.width();
        if !text.is_empty() {
            if color && e_ink && matches!(segment.style, Style::DiffContext) {
                result.push_str("\x1b[39m");
            } else if color {
                result.push_str(&format!("\x1b[{}m", codes(segment.style, theme)));
                if theme == 0 || theme == 2 {
                    if let Some(syntax) = segment.syntax {
                        result.push_str(&format!("\x1b[{}m", syntax_code(syntax)));
                    }
                }
            }
            result.push_str(text);
            if color {
                result.push_str("\x1b[0m");
            }
        }
        if cells >= width || (text != printable && hint.is_none()) {
            break;
        }
    }
    // Only finite physical terminal rows receive background padding. Plain
    // details use usize::MAX and must never allocate a terminal-width suffix.
    if color && width <= u16::MAX as usize && cells < width {
        let background = line.0.first().and_then(|span| match span.style {
            Style::RemovedGutter => Some(Style::Removed),
            Style::AddedGutter => Some(Style::Added),
            _ => None,
        });
        if let Some(background) = background {
            result.push_str(&format!("\x1b[{}m", codes(background, theme)));
            result.push_str(&" ".repeat(width - cells));
            result.push_str("\x1b[0m");
        }
    }
    result
}
/// A bold heading line, as `Edit file` above an approval preview.
pub fn heading(text: &str) -> Line {
    Line(vec![span(text, Style::Current)])
}
/// A dedicated full-width row that can be re-centered on resize.
pub(crate) fn compaction_rule(width: usize) -> Line {
    compaction_rule_for(width, crate::compaction::CompactionKind::Standard)
}

pub(crate) fn compaction_rule_for(width: usize, kind: crate::compaction::CompactionKind) -> Line {
    let mut rule = span(
        crate::compaction::rule_line_for(width, kind),
        Style::TerminalDefault,
    );
    rule.compaction_rule = Some(kind);
    Line(vec![rule])
}

impl Line {
    pub(crate) fn is_compaction_rule(&self) -> bool {
        self.compaction_rule_kind().is_some()
    }

    pub(crate) fn compaction_rule_kind(&self) -> Option<crate::compaction::CompactionKind> {
        self.0.first().and_then(|span| span.compaction_rule)
    }
}

/// One line in a single style.
pub fn styled(text: &str, style: Style) -> Line {
    Line(vec![span(text, style)])
}
/// A plain line in the body color.
pub fn body(text: &str) -> Line {
    Line(vec![span(text, Style::Body)])
}
/// A line in the failure color.
pub fn failure(text: &str) -> Line {
    Line(vec![span(text, Style::Failure)])
}
pub fn muted(summary: &str) -> Line {
    Line(vec![span(summary, Style::Muted)])
}
pub fn success(summary: &str) -> Line {
    Line(vec![
        span("\u{25cf} ", Style::Success),
        span(summary, Style::Muted),
    ])
}
pub(crate) const RUNNING_MARKER: &str = "○ ";
pub(crate) const FINISHED_MARKER: &str = "● ";

pub(super) fn strip_call_marker(text: &str) -> Option<&str> {
    text.strip_prefix(RUNNING_MARKER)
        .or_else(|| text.strip_prefix(FINISHED_MARKER))
}

pub(super) fn mark_running(line: &mut Line) {
    if let Some(marker) = line
        .0
        .first_mut()
        .filter(|span| span.text == FINISHED_MARKER)
    {
        marker.text = RUNNING_MARKER.into();
        marker.style = Style::TerminalDefault;
    }
}

pub(crate) fn running_tool_call(label: &str, number: Option<usize>) -> Line {
    let mut line = tool_call(label, "", false);
    mark_running(&mut line);
    if let Some(number) = number {
        number_header(&mut line, number);
    }
    line
}

/// The header of a finished tool call: `● Bash(ls -la) · 0.1s`.
pub fn tool_call(label: &str, detail: &str, failed: bool) -> Line {
    let label = deepseek_code_core::fs::display_paths(label);
    let label = label.as_ref();
    let marker_style = if failed {
        Style::Failure
    } else {
        Style::Success
    };
    let mut spans = vec![span(FINISHED_MARKER, marker_style)];
    if let Some((name, rest)) = label.split_once('(') {
        if !name.is_empty() {
            spans.push(span(name, Style::ToolName));
            spans.push(span(format!("({rest}"), Style::TerminalDefault));
        } else {
            spans.push(span(label, Style::TerminalDefault));
        }
    } else {
        spans.push(span(label, Style::ToolName));
    }
    if !detail.is_empty() {
        spans.push(span(format!(" \u{b7} {detail}"), Style::TerminalDefault));
    }
    Line(spans)
}
/// Puts a shell command's number left of its header: `● #3 Bash(ls -la)`.
pub fn number_header(line: &mut Line, number: usize) {
    let at = usize::from(
        line.0
            .first()
            .is_some_and(|first| strip_call_marker(&first.text) == Some("")),
    );
    line.0.insert(at, span(format!("#{number} "), Style::Muted));
}
/// The `⎿  Running…` row under a call that has not finished.
pub fn running(detail: &str) -> Line {
    Line(vec![span("  \u{23bf}  ", Style::TerminalDefault), span(format!("Running\u{2026}{detail}"), Style::Muted)])
}
/// One todo under `Update Todos`: done items struck through, the current one bold.
pub fn todo_item(text: &str, status: &str, first: bool) -> Line {
    let (mark, style) = match status {
        "completed" => ("\u{2612} ", Style::Done),
        "in_progress" => ("\u{2610} ", Style::CurrentTodo),
        _ => ("\u{2610} ", Style::TerminalDefault),
    };
    Line(vec![
        span(if first { "  \u{23bf}  " } else { "     " }, Style::Muted),
        span(mark, style),
        span(text, style),
    ])
}
/// One line of a tool result under its header, as `  ⎿  text`.
pub fn tool_output(text: &str, first: bool, _failed: bool) -> Line {
    Line(vec![
        span(if first { "  \u{23bf}  " } else { "     " }, Style::TerminalDefault),
        span(text, Style::TerminalDefault),
    ])
}
fn changed_span(text: &str, other: &str) -> (usize, usize) {
    let prefix = text
        .chars()
        .zip(other.chars())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    let tail = text[prefix..]
        .chars()
        .rev()
        .zip(other[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(ch, _)| ch.len_utf8())
        .sum::<usize>();
    (prefix, text.len() - tail)
}
pub fn change(output: &str, failed: bool) -> Option<Vec<Line>> {
    change_in_workspace(output, failed, None)
}

pub fn change_in_workspace(
    output: &str,
    failed: bool,
    workspace: Option<&std::path::Path>,
) -> Option<Vec<Line>> {
    if failed {
        return None;
    }
    let output: Value = serde_json::from_str(output).ok()?;
    if output["success"] != true {
        return None;
    }
    // ApplyPatch reports one entry per file; show a bounded set with a clear
    // count of the files that are not expanded.
    if let Some(changes) = output["changes"].as_array().filter(|changes| !changes.is_empty()) {
        let mut result = Vec::new();
        let mut shown = 0;
        for change in changes {
            if shown >= 3 {
                break;
            }
            let file_change = &change["file_change"];
            if file_change["verified"] != true || file_change["version"] != 1 {
                continue;
            }
            let path = change["path"].as_str()?;
            let verb = match change["action"].as_str().unwrap_or("updated") {
                "added" => "Added",
                "deleted" => "Deleted",
                "moved" => "Moved",
                _ => "Updated",
            };
            let display = super::display_path::label(path, workspace);
            let (verb_style, path_style) = if verb == "Updated" {
                (Style::TerminalDefault, Style::TerminalDefault)
            } else {
                (Style::ToolName, Style::TranscriptBody)
            };
            result.push(Line(vec![
                span("\u{25cf} ", Style::Success),
                span(verb, verb_style),
                span(
                    format!(
                        " {display} (+{} -{})",
                        file_change["added"].as_u64().unwrap_or(0),
                        file_change["removed"].as_u64().unwrap_or(0)
                    ),
                    path_style,
                ),
            ]));
            if let Some(notice) = file_change["notice"].as_str() {
                result.push(Line(vec![span(format!("  {notice}"), Style::Muted)]));
                shown += 1;
                continue;
            }
            result.extend(file_diff_rows(file_change, path, true)?);
            shown += 1;
        }
        if shown == 0 {
            return None;
        }
        if changes.len() > shown {
            result.push(Line(vec![span(
                format!("  \u{2026} {} more changed file(s)", changes.len() - shown),
                Style::Muted,
            )]));
        }
        return Some(result);
    }
    if output["file_change"]["verified"] != true || output["file_change"]["version"] != 1 {
        return None;
    }
    let change = &output["file_change"];
    let path = change["path"].as_str()?;
    let display_path = super::display_path::label(path, workspace);
    // As in the reference CLI: `● Updated src/a.rs (+7 -0)`, the diff below.
    let mut result = vec![Line(vec![
        span("\u{25cf} ", Style::Success),
        span("Updated", Style::TerminalDefault),
        span(
            format!(
                " {display_path} (+{} -{})",
                change["added"].as_u64().unwrap_or(0),
                change["removed"].as_u64().unwrap_or(0)
            ),
            Style::TerminalDefault,
        ),
    ])];
    if let Some(notice) = change["notice"].as_str() {
        result.push(Line(vec![span(format!("  {notice}"), Style::Muted)]));
        return Some(result);
    }
    if let Some(notes) = change["format_notes"].as_array() {
        for note in notes.iter().filter_map(Value::as_str) {
            result.push(muted(&format!("  {note}")));
        }
    }
    result.extend(file_diff_rows(change, path, true)?);
    Some(result)
}
/// Numbered `+`/`-` rows of a `file_change` value, with word highlights.
pub fn diff_rows(change: &Value, path: &str) -> Option<Vec<Line>> {
    file_diff_rows(change, path, false)
}

fn file_diff_rows(change: &Value, path: &str, transcript: bool) -> Option<Vec<Line>> {
    let rows = change["rows"].as_array()?;
    let mut result = Vec::new();
    for (index, row) in rows.iter().take(120).enumerate() {
        let kind = row["kind"].as_str().unwrap_or("context");
        let text = row["text"].as_str().unwrap_or("");
        let (base, word, gutter, sign) = match kind {
            "removed" => (
                Style::Removed,
                Style::RemovedWord,
                Style::RemovedGutter,
                "-",
            ),
            "added" => (Style::Added, Style::AddedWord, Style::AddedGutter, "+"),
            _ if transcript => (Style::DiffContext, Style::DiffContext, Style::Muted, " "),
            _ => (Style::Body, Style::Body, Style::Muted, " "),
        };
        let (base, gutter) = if transcript && matches!(kind, "added" | "removed") {
            (Style::TerminalDefault, Style::TranscriptGutter { added: kind == "added" })
        } else {
            (base, gutter)
        };
        let number = row[if kind == "removed" {
            "old_line"
        } else {
            "new_line"
        }]
        .as_u64()
        .unwrap_or(0);
        let mut spans = vec![span(format!("  {number:>5} {sign}"), gutter)];
        let other = if kind == "removed" {
            rows.get(index + 1).filter(|next| next["kind"] == "added")
        } else if kind == "added" {
            index
                .checked_sub(1)
                .and_then(|prev| rows.get(prev))
                .filter(|prev| prev["kind"] == "removed")
        } else {
            None
        };
        let changed = other
            .and_then(|row| row["text"].as_str())
            .map(|other| changed_span(text, other));
        let syntax = kind != "removed"
            && std::path::Path::new(path)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ["js", "jsx", "ts", "tsx", "rs", "json"].contains(&ext));
        spans.extend(painted(text, base, word, changed, syntax));
        result.push(Line(spans));
    }
    if change["truncated"] == true {
        result.push(Line(vec![span(
            "  Diff truncated to 120 lines / 32 KiB",
            Style::Muted,
        )]));
    }
    Some(result)
}
pub fn details(name: &str, output: &str, failed: bool) -> Option<String> {
    matches!(name, "Write" | "Edit" | "MultiEdit" | "ApplyPatch")
        .then(|| change(output, failed))
        .flatten()
        .map(|lines| plain(&lines))
}

/// Tabs as a terminal shows them, to the next multiple of eight columns, so
/// a tab-indented preview keeps its shape.
pub(super) fn expand_tabs(line: &str) -> String {
    let mut out = String::new();
    for ch in line.chars() {
        if ch == '\t' {
            let width = unicode_width::UnicodeWidthStr::width(out.as_str());
            out.push_str(&" ".repeat(8 - width % 8));
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn plain(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|line| render(line, usize::MAX, false))
        .collect::<Vec<_>>()
        .join("\n")
}
#[cfg(test)]
mod tests {
    use super::*;
    // Palette assertions are independent of concurrently running /config tests.
    fn render(line: &Line, width: usize, color: bool) -> String {
        render_with_theme(line, width, color, 0)
    }

    #[test]
    fn compaction_replay_uses_the_default_foreground_in_every_theme() {
        let rows = crate::compaction::boundary_rows(None, "multi-line\nsummary", 40);
        for theme in 0..6 {
            for line in &rows {
                let text = render_with_theme(line, 40, true, theme);
                assert!(
                    !text.contains("38;") && !text.contains("48;"),
                    "{theme}: {text:?}"
                );
                assert!(line
                    .0
                    .iter()
                    .all(|span| matches!(span.style, Style::TerminalDefault)));
            }
        }
    }

    #[test]
    fn selected_palette_controls_text_highlights_and_padding() {
        let line = Line(vec![
            span("+", Style::AddedGutter),
            span("42", Style::AddedWord),
        ]);
        for (theme, base, word) in [
            (0, "48;2;2;40;0", "48;2;4;71;0"),
            (1, "48;2;220;245;220", "48;2;170;225;170"),
            (2, "48;2;0;25;62", "48;2;0;45;95"),
            (3, "48;2;220;235;255", "48;2;170;205;245"),
        ] {
            let rendered = render_with_theme(&line, 8, true, theme);
            assert!(rendered.contains(word));
            assert!(rendered.ends_with(&format!("{base}m     \x1b[0m")));
            assert_eq!(render_with_theme(&line, 8, false, theme), "+42");
        }
        for theme in [4, 5] {
            let rendered = render_with_theme(&line, 8, true, theme);
            assert!(rendered.contains("\x1b[32;47m42"));
            assert!(rendered.ends_with("\x1b[32m     \x1b[0m"));
            assert!(!rendered.contains(";2;"));
        }
    }

    #[test]
    fn terminal_default_restores_default_colors_in_every_theme() {
        let line = styled("Task details", Style::TerminalDefault);
        for theme in 0..=5 {
            assert_eq!(
                render_with_theme(&line, 80, true, theme),
                "\x1b[0;39;49mTask details\x1b[0m"
            );
        }
    }

    #[test]
    fn typed_colors_sanitize_controls_and_bound_unicode_width() {
        let line = Line(vec![span("\x1b[2J\u{4e2d}ab", Style::AddedWord)]);
        assert_eq!(render(&line, 6, false), "[2J\u{4e2d}a");
        let colored = render(&Line(vec![span("42", Style::AddedWord)]), 8, true);
        assert!(colored.contains("48;2;4;71;0"));
        assert!(colored.ends_with("\x1b[0m"));
        assert_eq!(
            changed_span("\u{4e2d}\u{6587}41!", "\u{4e2d}\u{6587}42!"),
            (7, 8)
        );
    }
    #[test]
    fn e_ink_diff_context_uses_terminal_foreground_without_recoloring_changes() {
        let change = serde_json::json!({"rows": [
            {"kind":"context","new_line":8,"text":"const value = 42;"},
            {"kind":"removed","old_line":9,"text":"return 1;"},
            {"kind":"added","new_line":9,"text":"return 2;"}
        ]});
        let lines = file_diff_rows(&change, "a.ts", true).unwrap();
        for theme in 0..6 {
            let _normal = crate::terminal::presentation::scoped(false, false);
            let render = |row: &Line| render_with_theme(row, 80, true, theme);
            let normal: Vec<_> = lines.iter().map(render).collect();
            assert_eq!(normal[0], render(&diff_rows(&change, "a.ts").unwrap()[0]));
            let _ink = crate::terminal::presentation::scoped(true, false);
            let ink = render(&lines[0]);
            let (number, body) = ink.split_once("\x1b[0m").unwrap();
            assert_eq!(number, normal[0].split_once("\x1b[0m").unwrap().0);
            assert_eq!(
                body.replace("\x1b[39m", "").replace("\x1b[0m", ""),
                "const value = 42;"
            );
            assert!(body.starts_with("\x1b[39m"));
            assert_eq!(render(&lines[1]), normal[1]);
            assert_eq!(render(&lines[2]), normal[2]);
        }
    }

    #[test]
    fn verified_replacement_only_highlights_changed_characters() {
        let output = serde_json::json!({"success":true,"file_change":{"version":1,"verified":true,"path":"a.ts","added":1,"removed":1,"rows":[{"kind":"removed","old_line":1,"text":"return 41;"},{"kind":"added","new_line":1,"text":"return 42;"}]}});
        let lines = change(&output.to_string(), false).unwrap();
        assert_eq!(plain(&lines),"\u{25cf} Updated a.ts (+1 -1)\n      1 -return 41;\n      1 +return 42;");
        let removed = render(&lines[1], 80, true);
        let added = render(&lines[2], 80, true);
        assert!(!removed.contains("48;2;61;1;0"));
        assert!(removed.contains("48;2;92;2;0"));
        assert!(!added.contains("48;2;2;40;0"));
        assert!(added.contains("48;2;4;71;0"));
        assert!(change(&output.to_string(), true).is_none());
        for width in [0, 1, 8, 12] {
            let plain = render(&lines[1], width, false);
            assert!(unicode_width::UnicodeWidthStr::width(plain.as_str()) <= width);
            assert!(!plain.contains('\x1b'));
        }
    }
    #[test]
    fn workspace_diff_title_keeps_full_detail_and_styling() {
        let workspace = std::env::temp_dir().join("diff workspace");
        let path = workspace.join("中文 file.ts");
        let output = serde_json::json!({"success":true,"file_change":{"version":1,"verified":true,"path":path,"added":1,"removed":0,"rows":[{"kind":"added","new_line":1,"text":"const answer = 42;"}]}}).to_string();
        let full = change(&output, false).unwrap();
        let preview = change_in_workspace(&output, false, Some(&workspace)).unwrap();
        assert!(plain(&full).contains(&path.to_string_lossy().to_string()));
        assert!(plain(&preview).starts_with("● Updated 中文 file.ts (+1 -0)\n"));
        for (original, shown) in full.iter().skip(1).zip(preview.iter().skip(1)) {
            assert_eq!(render(original, 100, true), render(shown, 100, true));
        }
    }
    #[test]
    fn typescript_tokens_match_reference_foregrounds() {
        let line = Line(painted(
            "export function answer(): number { return 42; }",
            Style::Added,
            Style::AddedWord,
            None,
            true,
        ));
        let rendered = render(&line, 120, true);
        for code in [
            "38;2;249;38;114",
            "38;2;102;217;239",
            "38;2;166;226;46",
            "38;2;190;132;255",
        ] {
            assert!(rendered.contains(code), "missing {code}");
        }
    }
    #[test]
    fn diff_rows_fill_finite_width_with_base_background_only() {
        for (gutter, word, base_code) in [
            (Style::AddedGutter, Style::AddedWord, "48;2;2;40;0"),
            (Style::RemovedGutter, Style::RemovedWord, "48;2;61;1;0"),
        ] {
            let line = Line(vec![span("+", gutter), span("x", word)]);
            let rendered = render(&line, 8, true);
            assert!(rendered.ends_with("      \x1b[0m"));
            let padding = rendered.rsplit_once("\x1b[0m\x1b[").unwrap().1;
            assert!(
                padding.contains(base_code),
                "padding must not use the changed-word background"
            );
            assert_eq!(render(&line, 8, false), "+x");
            assert_eq!(render(&line, usize::MAX, false), "+x");
            assert!(render(&line, usize::MAX, true).len() < 200);
            assert_eq!(render(&line, 0, true), "");
        }
        let value = serde_json::json!({"success":true,"file_change":{"version":1,"verified":true,"path":"x","added":2,"removed":0,"rows":[]}});
        assert!(plain(&change(&value.to_string(), false).unwrap())
            .starts_with("\u{25cf} Updated x (+2 -0)"));
    }
    #[test]
    fn collapsed_change_says_a_click_expands_it() {
        let _presentation = crate::terminal::presentation::scoped(false, true);
        let lines = vec![success("Updated a.rs (+6 -0)"), muted("note")];
        let collapsed = collapsed_change(&lines);
        assert!(plain(&collapsed[..1]).ends_with("Updated a.rs (+6 -0) (click to expand)"));
        // The full form keeps its plain heading.
        assert!(plain(&lines[..1]).ends_with("Updated a.rs (+6 -0)"));
    }

    #[test]
    fn failed_output_has_no_success_diff() {
        assert!(change(r#"{"success":false}"#, false).is_none());
        assert!(change("{}", true).is_none());
    }
}

pub(super) const EXPAND_HINT: &str = " (click to expand)";
pub(super) const PREVIEW_HINT: &str = " (click to preview)";

pub(super) fn disclosure_hint(line: &Line) -> Option<&str> {
    let last = line.0.last()?;
    if !matches!(last.text.as_str(), EXPAND_HINT | PREVIEW_HINT) || !matches!(last.style, Style::Muted) {
        return None;
    }
    // Installations use one clickable row even in the default preview layout.
    (super::presentation::current().compact
        || line.0.iter().any(|s| matches!(s.style, Style::ToolName) && s.text == "McpInstall"))
        .then_some(last.text.as_str())
}

pub(super) fn disclosure_header(mut line: Line, hint: &str) -> Line {
    line.0.push(span(hint, Style::Muted));
    line
}

/// Show up to four changed rows in the default preview.
pub fn collapsed_change(lines: &[Line]) -> Vec<Line> {
    let mut preview: Vec<_> = lines
        .first()
        .cloned()
        .map(|line| disclosure_header(line, EXPAND_HINT))
        .into_iter()
        .collect();
    if !super::presentation::current().compact {
        preview.extend(
            lines
                .iter()
                .skip(1)
                .filter(|line| {
                    line.0
                        .iter()
                        .any(|span| matches!(span.style, Style::TranscriptGutter { .. }))
                })
                .take(4)
                .cloned(),
        );
    }
    preview
}
