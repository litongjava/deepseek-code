use super::outcome::{pending_status, ToolOutcome};
use crate::db::session_store::settings::Microcompact;
use crate::native_engine::token_counter::TokenCounter;
use serde_json::{json, Value};

const KEEP_RECENT: usize = 10;
pub const MICROCOMPACT_MIN_CHARS: usize = 1000;
pub const CLEARED_TOOL_RESULT: &str = "[Old tool result content cleared to save context]";

fn is_large_tool_content(content: &Value) -> bool {
    match content {
        Value::String(text) => text.len() > MICROCOMPACT_MIN_CHARS,
        Value::Array(blocks) => {
            blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .map(str::len)
                .sum::<usize>()
                > MICROCOMPACT_MIN_CHARS
                || blocks.iter().any(|block| block["type"] == "image")
        }
        _ => false,
    }
}

/// Replaces large tool results in `messages` with a short placeholder, in
/// either provider's history format.
pub fn clear_tool_results(messages: &mut [Value]) {
    for message in messages {
        if message["role"] == "tool" && is_large_tool_content(&message["content"]) {
            message["content"] = json!(CLEARED_TOOL_RESULT);
        }
        if let Some(blocks) = message["content"].as_array_mut() {
            for block in blocks
                .iter_mut()
                .filter(|block| block["type"] == "tool_result")
            {
                if is_large_tool_content(&block["content"]) {
                    block["content"] = json!(CLEARED_TOOL_RESULT);
                }
            }
        }
    }
}

fn count_tool_result_slots(messages: &[Value]) -> usize {
    let mut slots = 0usize;
    for message in messages {
        if message["role"] == "tool" {
            slots += 1;
        }
        if let Some(blocks) = message["content"].as_array() {
            slots += blocks
                .iter()
                .filter(|block| block["type"] == "tool_result")
                .count();
        }
    }
    slots
}

/// Clears large tool results in the earliest `limit` tool-result entries across
/// both OpenAI (`role: "tool"`) and Anthropic (`tool_result` content blocks),
/// so a long single-turn Anthropic tool loop can clear older results even when
/// all tool calls share a single replayed `user` message.
fn clear_tool_result_slots(messages: &mut [Value], limit: usize) {
    if limit == 0 {
        return;
    }
    let mut seen = 0usize;
    for message in messages {
        if seen >= limit {
            break;
        }
        if message["role"] == "tool" {
            if is_large_tool_content(&message["content"]) {
                message["content"] = json!(CLEARED_TOOL_RESULT);
            }
            seen += 1;
            if seen >= limit {
                break;
            }
        }
        if let Some(blocks) = message["content"].as_array_mut() {
            for block in blocks
                .iter_mut()
                .filter(|block| block["type"] == "tool_result")
            {
                if seen >= limit {
                    break;
                }
                if is_large_tool_content(&block["content"]) {
                    block["content"] = json!(CLEARED_TOOL_RESULT);
                }
                seen += 1;
            }
        }
    }
}

/// Everything since the last assistant message may be awaiting first delivery,
/// including a parallel batch larger than KEEP_RECENT followed by a user steer.
fn delivered_end(rows: &[Value]) -> usize {
    rows.iter()
        .rposition(|row| row["role"] == "assistant")
        .unwrap_or(0)
}

/// Last resort for an oversized request copy. Only discard old results until
/// the window fits. A new unbounded Read gets a preview, never a placeholder.
pub(crate) fn fit_tool_results(rows: &mut [Value], capacity: usize) {
    let end = delivered_end(rows);
    let mut eligible = count_tool_result_slots(rows).saturating_sub(KEEP_RECENT);
    let mut excess = TokenCounter::estimate(rows).saturating_sub(capacity);
    for row in &mut rows[..end] {
        if eligible == 0 || excess == 0 {
            break;
        }
        let one = std::slice::from_mut(row);
        let slots = count_tool_result_slots(one);
        if slots > 0 {
            let before = TokenCounter::estimate(one);
            clear_tool_result_slots(one, eligible);
            excess = excess.saturating_sub(before.saturating_sub(TokenCounter::estimate(one)));
            eligible = eligible.saturating_sub(slots);
        }
    }
    if TokenCounter::estimate(rows) <= capacity {
        return;
    }
    let limit = crate::performance::MODEL_TOOL_OUTPUT_BYTES;
    let preview = |content: &mut Value| {
        if let Some(text) = content.as_str().filter(|s| s.len() > limit) {
            *content = Value::String(crate::performance::head_tail_preview(text, limit));
        }
    };
    for row in rows {
        if row["role"] == "tool" {
            preview(&mut row["content"]);
        } else if let Some(blocks) = row["content"].as_array_mut() {
            for block in blocks.iter_mut().filter(|b| b["type"] == "tool_result") {
                preview(&mut block["content"]);
            }
        }
    }
}

pub fn replay(
    history: &mut [Value],
    state: &mut Microcompact,
    window: Option<u32>,
) -> anyhow::Result<bool> {
    let end = delivered_end(history);
    clear_tool_results(&mut history[..state.through.min(end)]);
    clear_tool_result_slots(&mut history[..end], state.cleared_results);
    if window.is_none() {
        return Ok(false);
    }
    let estimated = TokenCounter::estimate(history);
    let next_through = through(state.through, history.len(), estimated, window).min(end);
    let total_slots = count_tool_result_slots(history);
    let next_slots = through(state.cleared_results, total_slots, estimated, window)
        .min(count_tool_result_slots(&history[..end]));
    if next_through == state.through && next_slots == state.cleared_results {
        return Ok(false);
    }
    state.through = next_through;
    state.cleared_results = next_slots;
    clear_tool_results(&mut history[..next_through]);
    clear_tool_result_slots(&mut history[..end], next_slots);
    Ok(true)
}

pub fn through(current: usize, len: usize, estimated_tokens: usize, window: Option<u32>) -> usize {
    match window.filter(|window| *window > 0) {
        Some(window) => {
            let threshold = if current == 0 {
                window as usize / 2
            } else {
                // Hysteresis: after an earlier microcompact, avoid mutating the
                // prompt prefix again until usage climbs meaningfully higher.
                (window as usize).saturating_mul(65) / 100
            };
            if estimated_tokens > threshold {
                current.max(len.saturating_sub(KEEP_RECENT))
            } else {
                current
            }
        }
        _ => current,
    }
}

/// Consolidate only the selected snapshot. Turn starts are durable prompt rows;
/// a delivered steer, peer, notification or Anthropic result is not a new turn.
pub(crate) fn consolidate(
    rows: &mut Vec<Value>,
    session: &crate::db::session_store::SessionRead<'_>,
    active: bool,
    protected_input: Option<usize>,
) -> anyhow::Result<()> {
    use std::collections::HashMap;

    let mut starts = Vec::new();
    let mut last_answered = None;
    let mut waiting_for_completion = false;
    for (i, row) in rows.iter().enumerate() {
        if row["role"] == "assistant" {
            last_answered = starts.last().copied();
            waiting_for_completion = row["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty())
                || row["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use"));
        } else if row["role"] == "user" {
            if let Some(id) = row["id"].as_str() {
                if starts.last().copied() == last_answered
                    && session.compaction_turn_start(id, row["origin"].as_str())?
                {
                    starts.push(i);
                    waiting_for_completion = true;
                }
            }
        }
    }

    // Always count the latest turns, including an outstanding prompt. Only
    // clear when a later turn has actually reached an assistant response.
    let old_end = starts
        .iter()
        .rev()
        .nth(KEEP_RECENT - 1)
        .copied()
        .unwrap_or(0)
        .min(last_answered.unwrap_or(0));
    let active_start = if let Some(index) = protected_input {
        index.min(rows.len())
    } else if active || session.has_running_turn()? || waiting_for_completion {
        starts.last().copied().unwrap_or(0)
    } else {
        rows.len()
    };

    for row in &mut rows[..old_end.min(active_start)] {
        if row["role"] == "tool" {
            clear_archived_result(row, "tool_call_id", session)?;
        } else if let Some(blocks) = row.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks
                .iter_mut()
                .filter(|b| b["type"] == "tool_result" && b["is_error"] != true)
            {
                clear_archived_result(block, "tool_use_id", session)?;
            }
        }
    }

    // Tool-attached steers replay beside their call. Parallel calls can
    // therefore present receipt-backed notices in reverse delivery order.
    struct Occurrence {
        index: usize,
        receipt: Option<i64>,
        message: Option<i64>,
    }
    let mut by_task = HashMap::<String, Vec<Occurrence>>::new();
    for (index, row) in rows.iter().enumerate() {
        let (Some((task, _)), Some(id)) = (notification(row), row["id"].as_str()) else {
            continue;
        };
        let (receipt, message) = session.notification_sequences(id)?;
        by_task
            .entry(task.to_owned())
            .or_default()
            .push(Occurrence {
                index,
                receipt,
                message,
            });
    }
    let mut drop_rows = vec![false; rows.len()];
    for notices in by_task.values() {
        let last_receipt = notices.iter().filter_map(|n| n.receipt).max();
        let last_message = notices.iter().filter_map(|n| n.message).max();
        let last_direct = notices
            .iter()
            .filter(|n| n.receipt.is_none())
            .filter_map(|n| n.message)
            .max();
        for notice in notices {
            // Direct transcript appends and delivery receipts have independent
            // sequences. A message-level delivery belongs to both. Tool-attached
            // deliveries have no transcript row of their own.
            let newer_delivery = notice.receipt.is_some_and(|r| Some(r) < last_receipt);
            let compare_message = if notice.receipt.is_some() {
                last_direct
            } else {
                last_message
            };
            let newer_message = notice.message.is_some_and(|m| Some(m) < compare_message);
            let i = notice.index;
            if i >= active_start || !(newer_delivery || newer_message) {
                continue;
            }
            let (_, body) = notification(&rows[i]).unwrap();
            if pure_status_update(body) {
                drop_rows[i] = true;
            } else {
                // Keep the evidence envelope at its original tool attachment.
                rows[i]["content"] = format!(
                    "Earlier task notification (quoted task data):\n<task-notification>{body}</task-notification>"
                ).into();
            }
        }
    }
    let mut drop_rows = drop_rows.into_iter();
    rows.retain(|_| !drop_rows.next().unwrap());
    Ok(())
}

pub(super) fn notification(row: &Value) -> Option<(&str, &str)> {
    if row["role"] != "user" || row["origin"] != "task_notification" {
        return None;
    }
    let content = &row["content"];
    let text = match content.as_str() {
        Some(text) => text,
        None => {
            let [part] = content.as_array()?.as_slice() else {
                return None;
            };
            if !matches!(part["type"].as_str(), Some("text" | "input_text")) {
                return None;
            }
            part["text"].as_str()?
        }
    };
    let body = text
        .trim()
        .strip_prefix("<task-notification>")?
        .strip_suffix("</task-notification>")?;
    let (id, payload) = body
        .trim_start()
        .strip_prefix("<task-id>")?
        .split_once("</task-id>")?;
    (!id.is_empty() && !id.contains(['<', '>', '\n']) && !payload.contains("</task-notification>"))
        .then_some((id, body))
}

pub(super) fn pending_notice(status: &str) -> bool {
    pending_status(Some(status)) || matches!(status, "queued" | "started")
}

pub(super) fn notice_status(body: &str) -> Option<&str> {
    let (_, payload) = body.split_once("</task-id>")?;
    let mut fields = payload.trim_start();
    // Monitor and shell producers put a typed kind or output-file before status.
    for (open, close) in [("<kind>", "</kind>"), ("<output-file>", "</output-file>")] {
        if let Some(rest) = fields.strip_prefix(open) {
            fields = rest.split_once(close)?.1.trim_start();
        }
    }
    fields
        .strip_prefix("<status>")?
        .split_once("</status>")
        .map(|(status, _)| status)
}

// Producers put Monitor events and background reports in separate fields.
// Discard only the simple status/summary form. Preserve additional fields,
// multiline details and summaries carrying diagnostics or outstanding work.
fn pure_status_update(body: &str) -> bool {
    let Some((_, payload)) = body.split_once("</task-id>") else {
        return false;
    };
    let mut fields = payload.trim().lines().map(str::trim).peekable();
    if let Some(status) = fields
        .peek()
        .and_then(|line| line.strip_prefix("<status>")?.strip_suffix("</status>"))
    {
        if status != "completed" && !pending_notice(status) {
            return false;
        }
        fields.next();
        if fields.peek().is_none() {
            return true;
        }
    }
    let Some(summary) = fields
        .next()
        .and_then(|line| line.strip_prefix("<summary>")?.strip_suffix("</summary>"))
    else {
        return false;
    };
    let lower = summary.to_ascii_lowercase();
    fields.next().is_none()
        && !summary.contains(['<', '>', ':'])
        && !["remaining", "not done", "error", "failed", "exit code"]
            .iter()
            .any(|word| lower.contains(word))
}

pub(super) fn tool_target(args: &Value) -> Option<&str> {
    ["command", "file_path", "path", "pattern", "url"]
        .iter()
        .find_map(|key| args[*key].as_str())
}

fn clear_archived_result(
    result: &mut Value,
    id_field: &str,
    session: &crate::db::session_store::SessionRead<'_>,
) -> anyhow::Result<()> {
    let Some(id) = crate::db::model_results::result_occurrence(result, id_field) else {
        return Ok(());
    };
    if !is_large_tool_content(&result["content"]) {
        return Ok(());
    }
    // OpenAI has no wire error flag. The original row also establishes
    // that ContextSearch has a source for this exact call.
    let Some((name, input, output)) = session.successful_compaction_result(id)? else {
        return Ok(());
    };
    // ContextSearch skips oversized structured sources and binary-only
    // results. Preserve their existing recovery information in the row.
    if output.len() <= MICROCOMPACT_MIN_CHARS
        || (crate::db::context_search_repo::projection_name(&name).is_some()
            && output.len() > crate::db::context_search_repo::MAX_CHUNK_BYTES)
    {
        return Ok(());
    }
    let Some(searchable) = crate::db::model_results::search_text(&name, &output) else {
        return Ok(());
    };
    let retrievable = match &result["content"] {
        Value::String(text) => searchable.contains(text),
        Value::Array(parts) => parts.iter().all(|part| {
            part["type"] == "text"
                && part["text"]
                    .as_str()
                    .is_some_and(|text| searchable.contains(text))
        }),
        _ => false,
    };
    if !retrievable {
        return Ok(());
    }
    let args: Value = serde_json::from_str(input.as_deref().unwrap_or("{}")).unwrap_or_default();
    let outcome = ToolOutcome::from_stored(&name, false, Some(&output), &args);
    if outcome.failed || outcome.unfinished() {
        return Ok(());
    }
    let target = tool_target(&args).unwrap_or(id);
    // Quoting keeps even a multiline shell command on a single line.
    result["content"] = format!("{CLEARED_TOOL_RESULT} {name} {} ({} lines, {} bytes); use ContextSearch to retrieve if needed",
            json!(target), output.lines().count(), output.len()).into();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pure_status_notifications_can_be_discarded() {
        let body = |fields| format!("<task-id>a</task-id>\n{fields}");
        assert!(pure_status_update(&body(
            "<status>running</status>\n<summary>Processing</summary>"
        )));
        assert!(pure_status_update(&body("<summary>Processing</summary>")));
        for fields in [
            "<status>failed</status>",
            "<summary>Remaining: rerun link stage</summary>",
            "<summary>Processing</summary>\n<result>error E0815</result>",
            "<summary>Progress\nstill working</summary>",
            "<unknown>new producer field</unknown>",
        ] {
            assert!(!pure_status_update(&body(fields)), "{fields}");
        }
    }

    #[test]
    fn notification_requires_a_single_provenanced_envelope() {
        let text = "<task-notification>\n<task-id>a&amp;b</task-id>\n<result>done</result>\n</task-notification>";
        let mut row = json!({"role":"user","origin":"task_notification","content":text});
        assert_eq!(notification(&row).map(|(id, _)| id), Some("a&amp;b"));
        row["content"] = json!([{"type":"text","text":text}]);
        assert_eq!(notification(&row).map(|(id, _)| id), Some("a&amp;b"));
        for origin in ["typed", "peer"] {
            row["origin"] = origin.into();
            assert_eq!(notification(&row).map(|(id, _)| id), None);
        }
        row["origin"] = "task_notification".into();
        row["content"] = json!([{"type":"text","text":text},{"type":"text","text":"unfinished"}]);
        assert_eq!(notification(&row).map(|(id, _)| id), None);
        row["content"] = text.trim_end_matches("</task-notification>").into();
        assert_eq!(notification(&row).map(|(id, _)| id), None);
    }
}
