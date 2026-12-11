//! Reminders about an unfinished or stale todo list.
use super::*;

const STALE_TODO_TURN_THRESHOLD: usize = 12;

const STALE_TODO_COOLDOWN_TURNS: usize = 12;

const MAX_REMINDER_TODO_ITEMS: usize = 8;

#[derive(Debug, Default)]
pub(super) struct TodoReminderState {
    turns_since_update: usize,
    pub(super) cooldown: usize,
}

impl TodoReminderState {
    pub(super) fn reset(&mut self) {
        self.turns_since_update = 0;
        self.cooldown = 0;
    }

    fn record_turn(&mut self, updated_todo: bool) -> Option<usize> {
        if updated_todo {
            self.reset();
            return None;
        }
        self.turns_since_update = self.turns_since_update.saturating_add(1);
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return None;
        }
        if self.turns_since_update >= STALE_TODO_TURN_THRESHOLD {
            self.cooldown = STALE_TODO_COOLDOWN_TURNS;
            return Some(self.turns_since_update);
        }
        None
    }
}

fn format_stale_todo_reminder(
    todos: &[crate::tools::tasks::TodoItem],
    turns_since_update: Option<usize>,
) -> Option<String> {
    let incomplete: Vec<_> = todos
        .iter()
        .filter(|item| item.status != "completed")
        .collect();
    if incomplete.is_empty() {
        return None;
    }
    let total = todos.len();
    let completed = total.saturating_sub(incomplete.len());
    let mut lines = Vec::new();
    for item in incomplete.iter().take(MAX_REMINDER_TODO_ITEMS) {
        let preview: String = item
            .content
            .chars()
            .filter(|ch| !ch.is_control())
            .take(160)
            .collect();
        lines.push(format!("- [{}] {}", item.status, preview.trim()));
    }
    if incomplete.len() > MAX_REMINDER_TODO_ITEMS {
        lines.push(format!(
            "- ... and {} more incomplete item(s)",
            incomplete.len() - MAX_REMINDER_TODO_ITEMS
        ));
    }
    let body = lines.join("\n");
    let header = match turns_since_update {
        Some(turns) => format!(
            "The session todo list still has {} incomplete item(s) ({completed}/{total} completed) and has not been updated for {turns} tool turn(s):",
            incomplete.len()
        ),
        None => format!(
            "Active session todo list ({completed}/{total} completed, {} remaining):",
            incomplete.len()
        ),
    };
    let instruction = match turns_since_update {
        Some(_) => "If you have started, completed, or changed any of these steps, call `TodoWrite` (or `dc-todo-write` inside Bash) now to keep the todo list synchronized with actual progress.",
        None => "Keep this list synchronized via `TodoWrite` (or `dc-todo-write` inside Bash) as you start (`in_progress`) and verify (`completed`) each step.",
    };
    Some(format!(
        "<system-reminder>\n{header}\n{body}\n\n{instruction}\n</system-reminder>"
    ))
}

pub(super) fn append_anthropic_user_reminder(messages: &mut Vec<AnthropicMessage>, reminder: String) {
    if let Some(last) = messages.last_mut() {
        if last.role == "user" {
            match &mut last.content {
                AnthropicContent::Text(text) => {
                    let existing = std::mem::take(text);
                    last.content = AnthropicContent::Blocks(vec![
                        ContentBlock::Text { text: existing },
                        ContentBlock::Text { text: reminder },
                    ]);
                }
                AnthropicContent::Blocks(blocks) => {
                    blocks.push(ContentBlock::Text { text: reminder });
                }
            }
            return;
        }
    }
    messages.push(AnthropicMessage {
        role: "user".into(),
        content: AnthropicContent::Text(reminder),
    });
}

pub(super) fn anthropic_last_assistant_called_todo_write(messages: &[AnthropicMessage]) -> bool {
    messages
        .iter()
        .rev()
        .find(|msg| msg.role == "assistant")
        .is_some_and(|msg| match &msg.content {
            AnthropicContent::Blocks(blocks) => blocks.iter().any(|block| {
                matches!(block, ContentBlock::ToolUse { name, input, .. } if is_todo_write_call(name, input))
            }),
            AnthropicContent::Text(_) => false,
        })
}

/// Whether a tool call replaces the todo list: `TodoWrite` itself, or a `Bash`
/// command that runs the `dc-todo-write` brush builtin.
pub(super) fn is_todo_write_call(name: &str, input: &Value) -> bool {
    name == "TodoWrite"
        || (name == "Bash"
            && input["command"]
                .as_str()
                .is_some_and(|command| command.contains(crate::tools::brush_todo::WRITE_COMMAND)))
}

pub(super) fn openai_last_assistant_called_todo_write(messages: &[OpenAIMessage]) -> bool {
    messages
        .iter()
        .rev()
        .find(|msg| msg.role == "assistant")
        .is_some_and(|msg| {
            msg.tool_calls.as_ref().is_some_and(|calls| {
                calls.iter().any(|call| {
                    let input = serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
                    is_todo_write_call(&call.function.name, &input)
                })
            })
        })
}

impl ToolLoopExecutor {
    async fn read_session_todos(&self) -> Vec<crate::tools::tasks::TodoItem> {
        let Some(root) = self
            .search_config_path
            .as_ref()
            .and_then(|path| crate::data_layout::data_root_of(path))
            .map(std::path::Path::to_path_buf)
        else {
            return Vec::new();
        };
        let Some(session) = self.conv_id.clone() else {
            return Vec::new();
        };
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tokio::task::spawn_blocking(move || {
                crate::tools::tasks::read_session_todos(&root, &session)
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
    }

    pub(super) async fn build_turn_start_todo_reminder(
        &mut self,
        last_assistant_called_todo_write: bool,
    ) -> Option<String> {
        if last_assistant_called_todo_write || !self.todo_write_available_or_loadable() {
            return None;
        }
        let todos = self.read_session_todos().await;
        let reminder = format_stale_todo_reminder(&todos, None)?;
        self.todo_reminder.reset();
        Some(reminder)
    }

    pub(super) async fn build_stale_todo_turn_reminder(
        &mut self,
        called_todo_write: bool,
    ) -> Option<String> {
        let turns = self.todo_reminder.record_turn(called_todo_write)?;
        if !self.todo_write_available_or_loadable() {
            return None;
        }
        let todos = self.read_session_todos().await;
        format_stale_todo_reminder(&todos, Some(turns))
    }
}

#[cfg(test)]
mod todo_reminder_tests {
    use super::*;
    use crate::tools::tasks::TodoItem;

    #[test]
    fn todo_reminder_state_enforces_threshold_cooldown_and_reset() {
        let mut state = TodoReminderState::default();
        for _ in 0..(STALE_TODO_TURN_THRESHOLD - 1) {
            assert_eq!(state.record_turn(false), None);
        }
        assert_eq!(state.record_turn(false), Some(STALE_TODO_TURN_THRESHOLD));
        for _ in 0..STALE_TODO_COOLDOWN_TURNS {
            assert_eq!(state.record_turn(false), None);
        }
        assert_eq!(
            state.record_turn(false),
            Some(STALE_TODO_TURN_THRESHOLD + STALE_TODO_COOLDOWN_TURNS + 1)
        );
        // Updating todos resets both counter and cooldown.
        assert_eq!(state.record_turn(true), None);
        for _ in 0..(STALE_TODO_TURN_THRESHOLD - 1) {
            assert_eq!(state.record_turn(false), None);
        }
        assert_eq!(state.record_turn(false), Some(STALE_TODO_TURN_THRESHOLD));
    }

    #[test]
    fn format_stale_todo_reminder_skips_completed_and_formats_remaining() {
        assert_eq!(format_stale_todo_reminder(&[], Some(4)), None);
        assert_eq!(
            format_stale_todo_reminder(
                &[TodoItem {
                    content: "Done".into(),
                    status: "completed".into(),
                }],
                None,
            ),
            None
        );

        let todos = vec![
            TodoItem {
                content: "Check env".into(),
                status: "completed".into(),
            },
            TodoItem {
                content: "Build JAR".into(),
                status: "in_progress".into(),
            },
            TodoItem {
                content: "Verify login".into(),
                status: "pending".into(),
            },
        ];

        let turn_start = format_stale_todo_reminder(&todos, None).unwrap();
        assert!(turn_start.starts_with("<system-reminder>\n"));
        assert!(turn_start.contains("1/3 completed, 2 remaining"));
        assert!(turn_start.contains("- [in_progress] Build JAR"));
        assert!(turn_start.contains("- [pending] Verify login"));
        assert!(!turn_start.contains("Check env"));

        let mid_turn = format_stale_todo_reminder(&todos, Some(4)).unwrap();
        assert!(mid_turn.contains("2 incomplete item(s) (1/3 completed)"));
        assert!(mid_turn.contains("4 tool turn(s)"));
        assert!(mid_turn.contains("TodoWrite"));
    }

    #[test]
    fn detects_last_assistant_todo_write_and_merges_anthropic_reminder() {
        let mut anthropic_msgs = vec![
            AnthropicMessage {
                role: "assistant".into(),
                content: AnthropicContent::Blocks(vec![ContentBlock::ToolUse {
                    id: "1".into(),
                    name: "TodoWrite".into(),
                    input: serde_json::json!({"todos": []}),
                }]),
            },
            AnthropicMessage {
                role: "user".into(),
                content: AnthropicContent::Text("continue".into()),
            },
        ];
        assert!(anthropic_last_assistant_called_todo_write(&anthropic_msgs));
        append_anthropic_user_reminder(&mut anthropic_msgs, "<system-reminder>hi</system-reminder>".into());
        assert_eq!(anthropic_msgs.len(), 2);
        match &anthropic_msgs[1].content {
            AnthropicContent::Blocks(blocks) => assert_eq!(blocks.len(), 2),
            _ => panic!("expected merged user blocks"),
        }

        let openai_msgs = vec![
            OpenAIMessage {
                role: "assistant".into(),
                content: OpenAIContent::Text(String::new()),
                tool_calls: Some(vec![crate::native_engine::openai_client::OpenAIToolCall {
                    id: "call_1".into(),
                    call_type: "function".into(),
                    function: crate::native_engine::openai_client::FunctionCall {
                        name: "Bash".into(),
                        arguments: "{}".into(),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
                provider_content: None,
            },
            OpenAIMessage {
                role: "user".into(),
                content: OpenAIContent::Text("continue".into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                provider_content: None,
            },
        ];
        assert!(!openai_last_assistant_called_todo_write(&openai_msgs));

        let bash_todo_msgs = vec![
            OpenAIMessage {
                role: "assistant".into(),
                content: OpenAIContent::Text(String::new()),
                tool_calls: Some(vec![crate::native_engine::openai_client::OpenAIToolCall {
                    id: "call_2".into(),
                    call_type: "function".into(),
                    function: crate::native_engine::openai_client::FunctionCall {
                        name: "Bash".into(),
                        arguments: r#"{"command":"cargo test && dc-todo-write --completed done"}"#.into(),
                    },
                }]),
                tool_call_id: None,
                reasoning_content: None,
                provider_content: None,
            },
            OpenAIMessage {
                role: "user".into(),
                content: OpenAIContent::Text("continue".into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                provider_content: None,
            },
        ];
        assert!(openai_last_assistant_called_todo_write(&bash_todo_msgs));
    }

    #[test]
    fn deepseek_v4_1_cwd_switch_helpers_match_prefix_and_payload() {
        assert!(is_deepseek_v4_1_model("deepseek-v4.1-flash"));
        assert!(is_deepseek_v4_1_model("opencode-go::deepseek-v4.1-pro"));
        assert!(is_deepseek_v4_1_model("provider/DeepSeek-V4.1"));
        assert!(!is_deepseek_v4_1_model("deepseek-v3"));
        assert!(!is_deepseek_v4_1_model("claude-sonnet-4"));

        let switched = json!({"cwd": "D:\\repo\\HuLa", "cwd_changed": true, "exit_code": 0}).to_string();
        assert_eq!(extract_switched_cwd(&switched).as_deref(), Some("D:\\repo\\HuLa"));
        let unchanged = json!({"cwd": "D:\\repo\\HuLa", "exit_code": 0}).to_string();
        assert_eq!(extract_switched_cwd(&unchanged), None);

        let reminder = build_cwd_switch_reminder("D:\\repo\\HuLa");
        assert!(reminder.starts_with("<system-reminder>"));
        assert!(reminder.contains("D:\\repo\\HuLa"));
        assert!(reminder.ends_with("</system-reminder>"));
    }
}
