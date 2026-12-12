use crate::db::session_store::ExecutorHistory;
#[cfg(test)]
#[path = "tests/auto_permission_tests.rs"]
mod auto_permission_tests;
#[path = "deep_research.rs"]
mod deep_research;
#[path = "delegation.rs"]
pub(crate) mod delegation;
#[path = "memory_maintenance.rs"]
mod memory_maintenance;
#[path = "history_replay.rs"]
mod history_replay;
#[cfg(test)]
#[path = "tests/hook_lifecycle_tests.rs"]
mod hook_lifecycle_tests;
#[path = "http_fetch.rs"]
mod http_fetch;
#[cfg(test)]
#[path = "tests/permission_denied_tests.rs"]
mod permission_denied_tests;
#[cfg(test)]
#[path = "tests/bash_coaching_reminder_tests.rs"]
mod bash_coaching_reminder_tests;
#[path = "pinned_shell.rs"]
mod pinned_shell;
#[path = "plan_tool.rs"]
mod plan_tool;
#[path = "script_workflow.rs"]
mod script_workflow;
// The embedded QuickJS bridge is unavailable where rquickjs is not linked.
#[path = "skill_tool.rs"]
mod skill_tool;
#[path = "tool_approval.rs"]
mod tool_approval;
#[path = "toolscript_bridge.rs"]
mod toolscript_bridge;
#[cfg(test)]
#[path = "tests/toolscript_bridge_tests.rs"]
mod toolscript_bridge_tests;

mod anthropic;
mod builtins;
mod calls;
mod catalog;
mod coaching;
mod command_patterns;
mod dispatch;
mod events;
mod openai;
mod permission_check;
mod questions;
mod rendering;
mod setup;
mod shell_cwd;
mod streaming;
mod todo_reminder;
mod turn;
mod web_fetch_batch;
mod web_page;
mod web_search_batch;

use builtins::*;
use calls::*;
pub use catalog::*;
use coaching::*;
use command_patterns::*;
pub use events::*;
use questions::*;
pub use shell_cwd::*;
use streaming::*;
use todo_reminder::*;
use turn::*;
use web_page::*;

use super::mcp_output::McpOutput;
use crate::mcp::states::McpState;
use crate::mcp::McpToolRegistry;
use crate::native_engine::anthropic_client::{
    AnthropicClient, AnthropicContent, AnthropicMessage, ContentBlock,
};
use crate::native_engine::context_compressor::{
    CompressionLevel, ContextCompressor, ContextWindow,
};
use crate::native_engine::engine_core::ReasoningMode;
use crate::native_engine::openai_client::{OpenAIClient, OpenAIContent, OpenAIMessage};
use crate::native_engine::provider_manager::{ApiFormat, ResolvedProvider};
use crate::native_engine::request_trace::RequestTrace;
use crate::native_engine::token_counter::TokenCounter;
use crate::permissions::{PermissionManager, PermissionResult};
use crate::prefetch::PrefetchEngine;
use crate::prompt::{code::adapt_tools, PromptProfile};
use crate::services::compaction::AutoCompactionGate;
use crate::streaming::sse_parser::{
    consume_sse_payloads, merge_tool_args, recover_malformed_tool_input,
};
use crate::tools::{get_tool_definitions, tool_load_names, TOOL_LOAD_NAME};
use anyhow::{anyhow, Context as _, Result};
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::time::{timeout, Duration};

#[cfg(test)]
#[path = "tests/search_integration_tests.rs"]
mod search_integration_tests;

#[cfg(test)]
#[path = "tests/web_fetch_tests.rs"]
mod web_fetch_tests;

#[cfg(test)]
#[path = "tests/code_prompt_tests.rs"]
mod code_prompt_tests;

#[cfg(test)]
#[path = "tests/tool_hooks_tests.rs"]
mod tool_hooks_tests;
#[cfg(test)]
#[path = "tests/sandbox_mode_tests.rs"]
mod sandbox_mode_tests;

#[cfg(test)]
#[path = "tests/builtin_failure_tests.rs"]
mod builtin_failure_tests;
#[cfg(test)]
#[path = "tests/parallel_tool_tests.rs"]
mod parallel_tool_tests;

#[cfg(test)]
#[path = "tests/turn_budget_tests.rs"]
mod turn_budget_tests;

#[cfg(test)]
#[path = "tests/tool_name_delta_tests.rs"]
mod tool_name_delta_tests;

#[cfg(test)]
#[path = "tests/resumed_stream_tests.rs"]
mod resumed_stream_tests;

#[cfg(test)]
#[path = "tests/occurrence_identity_tests.rs"]
mod occurrence_identity_tests;

#[cfg(test)]
#[path = "tests/responses_occurrence_tests.rs"]
mod responses_occurrence_tests;

#[cfg(test)]
#[path = "tests/reused_id_hooks_tests.rs"]
mod reused_id_hooks_tests;

#[cfg(test)]
#[path = "tests/durable_input_tests.rs"]
mod durable_input_tests;
#[cfg(test)]
#[path = "tests/goal_proposal_tests.rs"]
mod goal_proposal_tests;

#[cfg(test)]
#[path = "tests/tool_loading_policy_tests.rs"]
mod tool_loading_policy_tests;
#[cfg(test)]
#[path = "tests/tool_loading_tests.rs"]
mod tool_loading_tests;

#[cfg(test)]
#[path = "tests/tool_loading_restore_tests.rs"]
mod tool_loading_restore_tests;

#[path = "multimodal.rs"]
pub(super) mod multimodal;
#[cfg(test)]
#[path = "tests/multimodal_tests.rs"]
mod multimodal_tests;
#[path = "project_memory_context.rs"]
mod project_memory_context;
#[path = "provider_transcript.rs"]
mod provider_transcript;

struct InFlightWindow {
    /// Shard inputs already seen when reloading a compacted host conversation.
    shard_users: std::collections::HashSet<String>,
    /// Installed summary and host attachments, before the retained live suffix.
    boundary_len: usize,
    /// Standalone host reminder, never a user-authored row.
    reminder_row: Option<usize>,
}

type MessageAdditions = (Vec<String>, Vec<String>);

/// Strip the wire namespace once, before loading, hooks or permission checks.
fn unqualified_tool_name(name: &str) -> &str {
    name.strip_prefix("functions.").unwrap_or(name)
}

type WireRowEncoder<M> = fn(&ToolLoopExecutor, &[Value], &[MessageAdditions]) -> Result<Vec<M>>;

struct RenderedHistory<M> {
    normalized: Vec<Value>,
    wire_rows: Vec<M>,
}

pub struct ToolLoopExecutor {
    /// Selected model including a virtual context suffix omitted from the wire ID.
    pub(super) model_selector: String,
    pub(super) suggestion: Option<super::suggestion::SuggestionCapture>,
    provider: ResolvedProvider,
    auto_manual_interactive: bool,
    permission_host_available: bool,
    /// A host that serves one fixed mode (the remote MCP endpoint) instead of
    /// the mode active for the workspace.
    mode_override: Option<crate::modes::ModeConfig>,
    toolscript_approval: Option<toolscript_approval::WorkerApproval>,
    approval_origin: Option<crate::native_engine::permission_response::ToolScriptOrigin>,
    toolscript_hosts: Vec<toolscript_approval::HostTask>,
    local_goal_frontend: bool,
    /// The active history's estimated tokens and the model window, snapshotted
    /// by an interactive host before the turn. `None` keeps CompactContext
    /// unavailable, as in SDK, Desktop and child sessions.
    context_usage: Option<(u64, u64)>,
    compaction_queued: bool,
    auto_history: Vec<Value>,
    projected_results: model_output::AppliedOverrides,
    messages: Vec<Value>,
    /// The compact boundary the current `messages` were built from, supplied
    /// with them by the host. Never re-queried while a request is sent: the
    /// stored latest boundary may already describe a different transcript.
    context_boundary_id: Option<String>,
    applied_compaction: bool,
    /// Reports the persisted foreground shell `cwd` once at process start/resume
    /// and again after compaction, so the model never loses track of it while
    /// unchanged subsequent calls stay free of repeated `cwd` lines.
    shell_cwd_needs_report: Arc<std::sync::atomic::AtomicBool>,
    /// Shell directory of a foreground `Bash` call in the current turn that
    /// began with a redundant `cd`; taken when the turn's reminder is built.
    shell_redundant_cd: Arc<std::sync::Mutex<Option<String>>>,
    /// Per-category turn cooldowns for ephemeral `<system-reminder>` Bash
    /// coaching messages injected after tool results. Resets on compaction.
    bash_coaching: BashCoachingState,
    /// Tracks tool-calling turns since the last `TodoWrite` so an ephemeral
    /// `<system-reminder>` can prompt the model when saved todos go stale.
    todo_reminder: TodoReminderState,
    /// Frozen starting shell `cwd` and deferred commit outcomes for a turn
    /// containing 2+ foreground `Bash` calls, preventing mid-turn `cd` writes
    /// from leaking into sibling calls emitted in the same assistant turn.
    shell_cwd_batch: Arc<std::sync::Mutex<Option<TurnShellCwdBatch>>>,
    system_prompt: Option<String>,
    pub(super) file_editing_slot: Option<crate::prompt::file_editing::Slot>,
    /// Snapshotted per turn, not per request: a resumed executor can use a new mode.
    deep_confirmation_rule: Option<&'static str>,
    max_tokens: u32,
    max_tool_iterations: Option<usize>,
    response_schema: Option<Value>,
    event_tx: mpsc::Sender<EngineEvent>,
    anthropic_client: AnthropicClient,
    openai_client: OpenAIClient,
    workspace_cwd: String,
    /// Tool default only; never a project, configuration or permission root.
    fallback_cwd: Option<String>,
    mcp_registry: Option<Arc<McpToolRegistry>>,
    mcp_outputs: HashMap<String, McpOutput>,
    /// Files read or written in this conversation and the state seen then.
    file_state: super::file_state::FileState,
    mcp_tools: Vec<crate::tools::ToolDefinition>,
    mcp_read_only_tools: std::collections::HashSet<String>,
    /// Per-server MCP states, read again at the start of every turn.
    mcp_states: std::collections::BTreeMap<String, McpState>,
    mcp_generation: u64,
    streaming_tool_args: HashMap<String, StreamingToolCall>,
    conv_id: Option<String>,
    /// Optional stable cache routing scope (e.g. `subagent:web-fetch`) used
    /// instead of the per-session UUID when deriving `prompt_cache_key`.
    prompt_cache_scope: Option<String>,
    /// The assistant message that owns this turn's tool rows, when the host
    /// persists them. A ToolScript job uses it to write nested history
    /// records independently of the parent's ended turn.
    parent_message_id: Option<String>,
    executor_history: Option<ExecutorHistory>,
    answer_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>,
    permission_mailbox: crate::native_engine::permission_response::Mailbox,
    permission_interrupted: Arc<std::sync::Mutex<Option<String>>>,
    /// Notes the user attached to approvals, delivered after the tool results.
    approval_notes: Arc<std::sync::Mutex<Vec<String>>>,
    /// User-role `<system-reminder>` messages queued by `ToolLoad` (e.g. local
    /// OCR worker/model discovery when `OcrImage` is loaded) and injected on
    /// the next model request.
    pending_tool_load_reminders: Vec<String>,
    approved_call: Option<tool_approval::ExactApproval>,
    runtime_agents: super::runtime_agents::Catalog,
    provider_manager: Option<Arc<tokio::sync::Mutex<super::provider_manager::ProviderManager>>>,
    permission_manager: Option<Arc<PermissionManager>>,
    file_memory: Option<crate::services::memory_files::FileMemory>,
    browser: Option<crate::tools::browser::Backend>,
    edit_tool_profile: crate::services::customization::EditToolProfile,
    prompt_profile: PromptProfile,
    /// `<system-reminder>` blocks placed before the first user message's text
    /// in every request; never saved to the transcript.
    context_reminders: Vec<String>,
    session_system_rules: String,
    session_reminders: crate::prompt::SessionReminders,
    pub(super) knowledge_hints: Option<crate::project_knowledge::CardHints>,
    // None until the first binding is observed; Some(None) while suspended.
    replay_project_index: Option<Option<std::path::PathBuf>>,
    in_flight_window: Option<InFlightWindow>,
    /// The first typed input in the active turn, including later steers.
    protected_input: Option<usize>,
    pending_inputs: Vec<String>,
    replay_tools: Vec<crate::db::message_repo::ReplayToolRow>,
    replay_request_links: crate::services::tool_history::ToolRequestLinks,
    replay_snapshots: Vec<Value>,
    tool_order: i64,
    standalone_frontend: bool,
    /// Hook context and skill content recorded for earlier user messages.
    turn_context: Vec<crate::services::turn_context::Entry>,
    reasoning_mode: ReasoningMode,
    prefetch_engine: Option<Arc<PrefetchEngine>>,
    bundled_resources: Arc<crate::skills::bundled_resources::Resources>,
    search_config_path: Option<std::path::PathBuf>,
    allowed_tools: Option<Vec<String>>,
    /// The bound agent may run only read-only Bash commands, never background ones.
    read_only_shell: bool,
    learning_tools: Option<Arc<std::sync::Mutex<Vec<String>>>>,
    delegation_depth: usize,
    owned_children: delegation::OwnedChildren,
    child_resumes: Arc<AtomicUsize>,
    subagent_hook_context: Option<(String, String)>,
    delegation_parent: Option<(String, Arc<PermissionManager>)>,
    observed_parent_mode: std::sync::Mutex<Option<crate::permissions::PermissionMode>>,
    hooks: Option<Arc<crate::services::tool_hooks::HookRunner>>,
    /// Host load monitor. Attached only to main turns, never to summary turns.
    resource_monitor: Option<crate::services::resource_monitor::ResourceMonitor>,
    stop_hook_active: bool,
    stop_hook_blocks: u64,
    goal_db: Option<Arc<crate::db::session_store::Stores>>,
    skill_shell_active: bool,
    /// Deep-research children read pages as text: their quotes are checked
    /// against the fetched source, not against a model's answer about it.
    pub(super) raw_web_fetch: bool,
    pending_user_skill: Option<Value>,
    manual_skill_active: bool,
    durable_user_input: bool,
    turn_delivery: std::sync::Weak<std::sync::Mutex<crate::db::session_store::DeliveryOwner>>,
    require_pending_peer_message: bool,
    require_hook_wake: bool,
    /// Session ownership for this attempt. The executor retains the token for
    /// its whole lifetime - including the tail after public MessageStop - and
    /// releases it only when the executor (or its task) is dropped. A host
    /// that acquired the lease passes a shared `Arc` instead.
    pub(super) execution_lease:
        Option<std::sync::Arc<crate::services::session_messages::ExecutionLease>>,
    message_deliveries: usize,
    pending_plan_reset: Option<(String, crate::db::session_store::SessionDb)>,
    /// Added roots admitted for this turn, even if not usable in the current step.
    added_directories: Vec<AddedDirectory>,
    allowed_directories: Vec<std::path::PathBuf>,
    /// Built-in tools the model loaded with ToolLoad in this session, in load
    /// order.
    loaded_tools: LoadedTools,
    /// The names of the request the model is answering, or `None` before the
    /// first one, so a tool loaded in a batch is callable only from the next.
    exposed_tools: Option<std::collections::HashSet<String>>,
    /// Built-in names of this environment; they do not depend on the settings.
    builtin_names: std::sync::OnceLock<std::collections::HashSet<String>>,
    /// A tool the host is running itself (a bundled skill may drive one), which
    /// the loading gate must not refuse.
    host_tool: Option<String>,
    /// Durable Super Agent identity of this session, resolved by the host.
    pub(super) super_agent_role: crate::super_agent::Role,
    member_router: Option<crate::db::session_store::SessionDb>,
    super_agent_member: Option<crate::super_agent::MemberRole>,
    super_agent: Option<crate::super_agent::crp::ToolRuntime>,
    /// Unique per executor/turn, so an occurrence never collides with saved
    /// history or with a later turn after a resume.
    turn_scope: String,
    /// Monotonic per distinct execution within this turn.
    invocation_counter: u64,
    /// Total input tokens reported by the previous model response in this turn.
    last_reported_input_tokens: Option<u64>,
    /// Estimated message-history tokens sent in the previous model request.
    last_request_message_tokens: Option<u64>,
    /// Non-history request overhead (system prompt + tools + schema) observed in the previous request.
    last_request_overhead_tokens: u64,
    /// Emit a single failure warning while this turn continues uncompressed.
    auto_compaction_warned: bool,
    pub(super) compaction_gate: AutoCompactionGate,
    /// Where host reminders pushed now would be replayed: the turn-context key
    /// of the window's last row and the window length it was taken at. A push
    /// is recorded only while the window still ends at that row.
    reminder_anchor: Option<(String, usize)>,
}

#[derive(Debug, Clone)]
struct StreamingToolCall {
    name: String,
    accumulated_args: String,
}

struct PendingToolCall {
    /// Provider's raw id, used only to pair outgoing protocol messages.
    provider_id: String,
    /// Unique execution identity used by events, persistence and display.
    id: String,
    name: String,
    input: Value,
    /// Only reads, so it may run alongside its concurrency-safe neighbours.
    concurrent: bool,
}

struct Continuation<M> {
    messages: Vec<M>,
    iteration: usize,
    text: String,
    after_tools: bool,
}

/// Tools and system prompt for a single provider request.
struct PreparedRequest {
    anthropic_cache_breakpoints: Option<crate::performance::AnthropicCacheBreakpoints>,
    tools: Vec<crate::tools::ToolDefinition>,
    system_prompt: Option<String>,
}

enum CallStep {
    /// The call ended during its checks, or was a tool that runs inside them.
    Finished((Value, String, bool)),
    /// A builtin that passed every check and only has to run, with these arguments.
    Builtin(Value, bool),
}

struct PreparedCall {
    /// Present when hooks ran, for the PostToolUse step.
    pre_contexts: Option<Vec<String>>,
    step: CallStep,
    /// Some tools run during dispatch; a rejected call has no body time.
    inline_duration: Duration,
}

#[path = "model_tool_output.rs"]
mod model_output;
pub(crate) use model_output::{
    prepare_native_window, project_notification, project_result_content, seal_native_window,
};
pub(crate) use model_output::{projected_command_notes, AppliedOverrides};
#[path = "model_projection.rs"]
mod model_projection;
pub(crate) use model_projection::{
    eligible, has_qualifying_result, monitor_notification, project_for_model, Projected, Recovery,
};

pub(crate) fn model_tool_output(tool_name: &str, output: &str) -> String {
    model_output::render(tool_name, output, None)
}

fn uses_independent_deepseek_search(provider: &ResolvedProvider) -> bool {
    match provider
        .provider
        .web_search_strategy
        .as_deref()
        .unwrap_or("auto")
    {
        "deepseek_native" | "deepseek" => true,
        "auto" | "" => {
            provider.model.id.to_ascii_lowercase().contains("deepseek")
                || provider.provider.builtin_id.as_deref() == Some("deepseek")
                || reqwest::Url::parse(&provider.provider.base_url)
                    .ok()
                    .and_then(|url| url.host_str().map(String::from))
                    .as_deref()
                    == Some("api.deepseek.com")
        }
        _ => false,
    }
}

async fn independent_search_provider(
    path: Option<&std::path::Path>,
    chat: &ResolvedProvider,
) -> Result<ResolvedProvider> {
    // Read at call time so saving settings takes effect without restarting a turn.
    let settings = if let Some(path) = path {
        match tokio::fs::read(path).await {
            Ok(bytes) => serde_json::from_slice::<crate::config::AppConfig>(&bytes)
                .map_err(|_| anyhow!(crate::config::ui_language::text("Unable to read web search settings. Save the DeepSeek configuration again in Settings > Web Search.", "无法读取联网搜索设置，请重新保存 DeepSeek 配置。")))?
                .deepseek_search,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(_) => return Err(anyhow!(crate::config::ui_language::text("Unable to read web search settings. Check the configuration file permissions.", "无法读取联网搜索设置，请检查配置文件权限。"))),
        }
    } else {
        Default::default()
    };
    let defaults = crate::config::DeepSeekSearchConfig::default();
    if settings.api_key.trim().is_empty()
        && settings
            .provider
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        && settings.base_url == defaults.base_url
        && settings.model == defaults.model
    {
        let mut provider = chat.clone();
        provider.provider.web_search_strategy = Some("deepseek_native".into());
        return Ok(provider);
    }
    settings.resolved_provider()
}


#[path = "toolscript_approval.rs"]
pub(crate) mod toolscript_approval;

#[cfg(test)]
mod mcp_live_tests {
    use super::*;
    use crate::mcp::{McpServerConfig, McpServerManager, McpToolRegistry};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn dummy_provider() -> ResolvedProvider {
        ResolvedProvider {
            provider: serde_json::from_value(json!({
                "id": "fixture",
                "name": "Fixture",
                "base_url": "http://127.0.0.1:9",
                "api_key": "fixture-only",
                "api_format": "anthropic",
                "models": [],
                "enabled": true
            }))
            .unwrap(),
            model: serde_json::from_value(json!({
                "id": "test-model",
                "name": "test-model",
                "enabled": true,
                "supports_web_search": false
            }))
            .unwrap(),
        }
    }

    #[tokio::test]
    async fn mid_turn_sync_refreshes_tools_prunes_loaded_and_blocks_disabled_calls() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let mcp_path = data_dir.join("mcp-servers.json");
        std::fs::write(&mcp_path, r#"{"mcpServers":{}}"#).unwrap();
        let search_config = data_dir.join("config.json");
        std::fs::write(&search_config, "{}").unwrap();
        let fixture =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/live-mcp.cjs");

        let manager = Arc::new(McpServerManager::new(mcp_path));
        manager.initialize().await.unwrap();
        manager
            .add_server(McpServerConfig {
                id: "live".into(),
                name: "live".into(),
                command: "node".into(),
                args: vec![fixture.to_string_lossy().into()],
                env: HashMap::from([("REVISION".into(), "1".into())]),
                enabled: true,
                ..Default::default()
            })
            .await
            .unwrap();
        manager.start_server("live").await.unwrap();
        manager
            .set_server_state("live", McpState::OnDemand)
            .await
            .unwrap();

        let registry = Arc::new(McpToolRegistry::new(manager.clone()));
        let (tx, _rx) = mpsc::channel(8);
        let mut executor = ToolLoopExecutor::new(
            dummy_provider(),
            vec![],
            None,
            1024,
            tx,
            root.path().to_string_lossy().into_owned(),
            ReasoningMode::Standard,
        )
        .with_mcp_registry(registry)
        .with_search_config_path(search_config);

        executor.refresh_mcp_tools().await.unwrap();
        executor.loaded_tools.insert("mcp__live__probe".into());
        assert!(executor
            .mcp_tools
            .iter()
            .any(|tool| tool.name == "mcp__live__probe"));
        assert!(executor.sync_mcp_tools_if_changed().await.unwrap().is_none());

        // Disable mid-turn: next sync prunes loaded_tools and emits a reminder.
        manager.set_server_enabled("live", false).await.unwrap();
        let reminder = executor
            .sync_mcp_tools_if_changed()
            .await
            .unwrap()
            .expect("mid-turn disable must emit a reminder");
        assert!(reminder.contains("No longer available"), "{reminder}");
        assert!(reminder.contains("mcp__live__probe"), "{reminder}");
        assert!(!executor.loaded_tools.contains("mcp__live__probe"));

        // Re-enable mid-turn: next sync discovers it again and notifies the model.
        manager
            .set_server_state("live", McpState::User)
            .await
            .unwrap();
        manager.start_server("live").await.unwrap();
        let reminder = executor
            .sync_mcp_tools_if_changed()
            .await
            .unwrap()
            .expect("mid-turn enable must emit a reminder");
        assert!(reminder.contains("Now available"), "{reminder}");
        assert!(reminder.contains("mcp__live__probe"), "{reminder}");

        // Pre-dispatch check rejects calls if disabled after request preparation.
        executor.exposed_tools = Some(std::collections::HashSet::from(["mcp__live__probe".into()]));
        manager.set_server_enabled("live", false).await.unwrap();
        let (_, output, is_error) = executor
            .execute_tool_call("mcp__live__probe", &serde_json::json!({}), "call-1")
            .await;
        assert!(is_error);
        assert!(output.contains("disabled"), "{output}");

        manager.shutdown_all().await.unwrap();
    }
}
