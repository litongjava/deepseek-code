mod mcp_owner;
pub(crate) use mcp_owner::WorkerMcp;
#[cfg(test)]
use crate::fixture_sql::FixtureSql;
use deepseek_code_core::db::session_store::{ExecutorHistory, SegmentPlacement, SegmentUpdate};
use crate::terminal::input::TerminalInput;
use crate::{
    args::{Cli, OutputFormat, PermissionModeArg},
    config::Selection,
};
use anyhow::{bail, Context, Result};
use deepseek_code_core::services::session_worker::{McpOp, McpResult, RequestLaunch};
use deepseek_code_core::{
    cache::FileCache,
    db::message_repo,
    mcp::{McpServerManager, McpToolRegistry},
    native_engine::{
        engine_core::ChatRequest, provider_manager::ProviderManager, tool_loop::EngineEvent,
        NativeEngine,
    },
    permissions::PermissionMode,
    runtime::{self, RuntimePaths, SessionStore},
    services::resource_monitor::{ResourceMonitor, ResourceMonitorConfig},
};
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    sync::Arc,
};
use tokio::sync::Mutex;

/// One stdin reader for the entire REPL, also used for tool questions. A detached
/// OS thread avoids Tokio's uncancellable stdin read blocking runtime shutdown.
pub fn terminal_input() -> TerminalInput {
    TerminalInput::new()
}

/// A direct print/json owner that died cannot run its own `Drop` guard, so its
/// execution turn stays `running` forever. Settle it only after proving that no
/// process holds the execution lease, and never replay the request.
///
/// The lease is taken for the settlement itself only, so two resumed terminals
/// cannot settle concurrently; it is dropped before the caller displays
/// anything and is not observation.
fn settle_abandoned_turns(
    _paths: &RuntimePaths,
    store: &SessionStore,
    id: &str,
) -> Vec<deepseek_code_core::db::turn_repo::TurnRecord> {
    let Ok(history)=store.db.executor_history(id) else {return Vec::new()};
    let Ok(Some(lease))=history.execution_lease() else {return Vec::new()};
    history.settle_abandoned(&lease).unwrap_or_default()

}

/// A saved session whose recorded working directory is gone. History stays
/// readable, but every execution or mutation path stays closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingWorkspace {
    /// The recorded display workspace, which may still exist when another
    /// folder of a multi-folder project is gone.
    pub path: std::path::PathBuf,
    /// The folder or worktree path that actually disappeared.
    pub missing_path: std::path::PathBuf,
    pub reason: String,
}

/// Build a writable selection only from a genuine provider catalog.
///
/// A missing-workspace display snapshot may contain a force-enabled disabled
/// provider or a synthetic empty-URL placeholder; this rejects both so a
/// display-only entry can never be promoted into an executing binding.
fn writable_selection(
    providers: Vec<deepseek_code_core::native_engine::provider_manager::Provider>,
    provider_id: &str,
    model: &str,
) -> Result<Selection> {
    let provider = providers
        .iter()
        .find(|provider| provider.id == provider_id && provider.enabled)
        .context("selected provider is not enabled")?;
    anyhow::ensure!(
        deepseek_code_core::native_engine::provider_manager::resolve_model_selection(
            &provider.models,
            model
        )
        .is_some(),
        "selected model is not enabled"
    );
    Ok(Selection {
        providers,
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
    })
}

/// Whether a slash command only inspects the saved conversation.
///
/// Kept as one explicit boundary so a missing-directory session cannot mutate
/// the session, start hooks, run tools or open a mutating picker.
pub(crate) fn allowed_in_missing_workspace_readonly(command: &str, argument: &str) -> bool {
    let command = crate::command_catalog::canonical(command.trim());
    let argument = argument.trim();
    match command {
        "/resume" | "/history" | "/export" | "/copy" | "/copy-session-id" | "/context"
        | "/cost" | "/usage" | "/status" | "/sessions" | "/help" | "/vim"
        | "/scroll-speed" => true,
        "/exit" | "/quit" | "/agents" | "/subagents" => argument.is_empty(),
        "/theme" | "/color" | "/output-style" => argument.is_empty(),
        "/tasks" => {
            let mut parts = argument.split_whitespace();
            match parts.next() {
                None => true,
                Some(
                    "list" | "running" | "completed" | "failed" | "sessions" | "records",
                ) => parts.next().is_none(),
                Some("show") => true,
                _ => false,
            }
        }
        _ => false,
    }
}

/// Keep filesystem text from injecting terminal control sequences.
pub(crate) fn terminal_safe(value: &str) -> String {
    value.chars().filter(|ch| !ch.is_control()).collect()
}

/// The read-only action a REPL line would perform, or `None` when it is safe.
pub(crate) fn missing_workspace_rejected_action(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if line.starts_with('!') {
        return Some("shell commands".into());
    }
    if line.starts_with("# ") {
        return Some("memory notes".into());
    }
    let (command, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let canonical = crate::command_catalog::canonical(command);
    if canonical.starts_with('/') {
        if allowed_in_missing_workspace_readonly(canonical, argument) {
            return None;
        }
        return Some(format!("`{canonical}`"));
    }
    if argument.trim().is_empty()
        && matches!(
            canonical,
            "exit" | "quit" | ".exit" | ":q" | "help" | ".help" | ":h" | "status"
                | ".status" | "history" | ".history"
        )
    {
        return None;
    }
    Some("the prompt".into())
}

pub(crate) enum McpHost<'a> {
    Local,
    RemoteWorker,
    Resident(&'a WorkerMcp),
}

impl TryFrom<&Cli> for RequestLaunch {
    type Error = anyhow::Error;

    fn try_from(cli: &Cli) -> Result<Self> {
        Ok(Self {
            system: cli.system_prompt_text()?,
            schema: cli.response_schema()?,
            effort: cli.effort.clone(),
            max_tokens: cli.max_tokens,
        })
    }
}

pub struct Session {
    launch_tool_rules:
        std::collections::HashMap<String, deepseek_code_core::permissions::rules::PermissionAction>,
    request_launch: std::sync::Mutex<RequestLaunch>,
    pub(crate) binding_requester: String,
    launch_binding_rejected: bool,
    pub(crate) binding: deepseek_code_core::native_engine::session_binding::ActiveBinding,
    /// Restored sessions wait for explicit input before allowing idle model work.
    waiting_for_continue: std::sync::atomic::AtomicBool,
    /// Claimed notices may arrive just after a resumed screen displayed their committed rows.
    pub(crate) replayed_peer_notices: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Model requests spent in the current user-submitted run, for `--max-turns`.
    run_model_requests: std::sync::atomic::AtomicU64,
    /// `-p --output-format json` holds each result until no managed work can
    /// wake another turn, so stdout stays one JSON document.
    defer_json_result: std::sync::atomic::AtomicBool,
    pending_json_result: std::sync::Mutex<Option<Value>>,
    background_counts:
        std::sync::Mutex<Option<(String, crate::background_commands::BackgroundCounts)>>,
    /// Runtime-only options of the latest worker turn, retained for internal wakes.
    pub(crate) idle_launch: Option<(String, Arc<Cli>)>,
    pub(crate) pending_suggestion: std::sync::Mutex<Option<crate::prompt_suggestion::Pending>>,
    pub(crate) sdk_permissions: Option<Arc<crate::sdk::Permissions>>,
    pub(crate) sdk_interrupt: Option<tokio::sync::watch::Receiver<bool>>,
    pub(crate) sdk_content: Option<Value>,
    /// Stream-json user frames steered into the running turn, keyed by their
    /// handoff message id, replayed when the engine delivers them.
    pub(crate) sdk_steered_replays: Arc<std::sync::Mutex<std::collections::HashMap<String, Value>>>,
    pub(crate) initial_hook_message: Option<String>,
    /// One-shot user prompt to auto-submit on the next REPL iteration for the
    /// matching session id (e.g. launching an AI database search session).
    pending_initial_prompt: Option<(String, String)>,
    pub(crate) sdk_overrides: crate::sdk_initialization::Overrides,
    pub(crate) sdk_hooks: Option<crate::sdk_hooks::Runtime>,
    pub(crate) sdk_mcp: Arc<deepseek_code_core::mcp::sdk::Runtime>,
    pub(crate) sdk_mcp_transport: Option<Arc<crate::sdk_mcp::Transport>>,
    pub id: String,
    pub store: SessionStore,
    pub engine: NativeEngine,
    pub(crate) paths: RuntimePaths,
    pub(crate) permissions: Arc<deepseek_code_core::permissions::PermissionManager>,
    pub(crate) ide: Arc<deepseek_code_core::services::ide::IdeClient>,
    mcp: Option<Arc<McpServerManager>>,
    mcp_ready: Arc<tokio::sync::OnceCell<()>>,
    mcp_gate: Arc<Mutex<()>>,
    mcp_client: Mutex<deepseek_code_core::services::session_worker::McpClient>,
    extension_watch: Mutex<Option<deepseek_code_core::mcp::extension_watch::ExtensionWatch>>,
    /// Provider whose entry in this manager was populated using startup options.
    pub(crate) startup_provider: Option<crate::config::StartupProvider>,
    has_saved_providers: bool,
    /// The last provider catalog known to be genuinely writable. A read-only
    /// display snapshot is never stored here, so recreating a directory cannot
    /// promote a synthetic or force-enabled provider into a live binding.
    real_providers: Option<Vec<deepseek_code_core::native_engine::provider_manager::Provider>>,
    pub(crate) auto_route: bool,
    /// Host authority to select ordinary bypass; enabled for normal CLI launches.
    pub(crate) bypass_available: bool,
    /// Launched with `--full-access`: bypass mode is Full Access.
    pub(crate) full_access: bool,
    providers: Arc<Mutex<ProviderManager>>,
    pub(crate) workspace: std::path::PathBuf,
    /// Display-only reason the saved directory cannot be written.
    missing_workspace: Option<MissingWorkspace>,
    lifecycle_owned: bool,
    /// Whether this host owned lifecycle hooks before a missing-directory
    /// session temporarily suspended them.
    host_lifecycle_owned: bool,
    remote_relay: std::sync::Mutex<Option<deepseek_code_core::services::remote_control::Relay>>,
    /// Registry incarnation owned by this session; closed on resume or teardown.
    pub(crate) coordination:
        Option<deepseek_code_core::services::local_coordination::RegistryGuard>,
    /// Launch decision retained so a later incarnation registers the same root.
    coordination_context: Option<crate::local_coordination::CoordinationContext>,
    /// Whether this session registers itself or a host owns the only row.
    coordination_mode: crate::local_coordination::RegistrationMode,
}

/// Publishes `Active` for one turn and `Idle` on every exit, including errors
/// and cancellation. Only the typed activity value is ever published.
struct CoordinationActivity<'a>(
    Option<&'a deepseek_code_core::services::local_coordination::RegistryGuard>,
);

impl<'a> CoordinationActivity<'a> {
    fn new(
        guard: Option<&'a deepseek_code_core::services::local_coordination::RegistryGuard>,
    ) -> Self {
        if let Some(guard) = guard {
            guard.set_activity(deepseek_code_core::services::local_coordination::Activity::Active);
        }
        Self(guard)
    }
}

impl Drop for CoordinationActivity<'_> {
    fn drop(&mut self) {
        if let Some(guard) = self.0 {
            guard.set_activity(deepseek_code_core::services::local_coordination::Activity::Idle);
        }
    }
}

/// Takes back what the model has not read, steered or Tab-queued, in the order
/// it was sent. Background task notifications are not the user's to take back.
pub(crate) fn recall_queued(
    session: &Session,
    input: &mut Option<TerminalInput>,
    shown: &[String],
) -> Result<Vec<String>> {
    let mut recalled = session.selected_session()?.recall_cli_prompts()?;
    if let Some(input) = input.as_mut() {
        recalled.extend(input.take_prompts(shown));
    }
    recalled.sort_by_key(|text| {
        shown
            .iter()
            .position(|sent| sent == text)
            .unwrap_or(usize::MAX)
    });
    Ok(recalled)
}

/// The producer supplies the provenance and the original human text, if any.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnOrigin<'a> {
    User(&'a str),
    Alias(&'a str),
    Generated,
    Delegation,
    McpPrompt,
    Scheduled,
    Queue(&'a str, &'a Value),
    Continuation,
    GoalContinuation,
    ErrorResume,
    InitialHook,
    HookWake,
}

impl<'a> TurnOrigin<'a> {
    pub(crate) fn command_line(cli: &'a Cli, text: &'a str) -> Self {
        if let Some(literal) = cli.project_alias_input.as_deref() {
            return Self::Alias(literal);
        }
        match cli.generated_continuation {
            Some(crate::args::Continuation::Goal) => Self::GoalContinuation,
            Some(crate::args::Continuation::Resume) => Self::Continuation,
            Some(crate::args::Continuation::Delegation) => Self::Delegation,
            Some(crate::args::Continuation::McpPrompt) => Self::McpPrompt,
            Some(crate::args::Continuation::Scheduled) => Self::Scheduled,
            None if cli.prompt_origin
                == deepseek_code_core::services::background_sessions::PromptOrigin::Generated =>
            {
                Self::Generated
            }
            None => Self::User(cli.original_user_input.as_deref().unwrap_or(text)),
        }
    }

    pub(crate) fn worker_arguments(self, prompt: &str) -> Result<Vec<String>> {
        use crate::args::Continuation;
        use deepseek_code_core::services::background_sessions::PromptOrigin;
        let mut options = Vec::new();
        let provenance = match self {
            Self::Alias(literal) => {
                options.push(format!("--project-alias-input={literal}"));
                PromptOrigin::Generated
            }
            Self::User(raw) => {
                if raw != prompt {
                    options.push(format!("--original-user-input={raw}"));
                }
                PromptOrigin::Typed
            }
            Self::Generated => PromptOrigin::Generated,
            generated => {
                let continuation = match generated {
                    Self::GoalContinuation => Continuation::Goal,
                    Self::Continuation => Continuation::Resume,
                    Self::Delegation => Continuation::Delegation,
                    Self::McpPrompt => Continuation::McpPrompt,
                    Self::Scheduled => Continuation::Scheduled,
                    _ => bail!("This turn is already owned by the executing session"),
                };
                options.push(continuation.worker_argument().into());
                PromptOrigin::Generated
            }
        };
        options.extend(provenance.arguments(prompt));
        Ok(options)
    }

    fn admit(
        self,
        shard: &deepseek_code_core::db::session_store::SessionDb,
        display: &str,
        content: Option<&Value>,
    ) -> Result<String> {
        match self {
            Self::Alias(literal) => shard.admit_alias(display, content, literal),
            Self::Queue(tag, payload) => shard.admit_prompt(display, Some(payload), tag),
            _ => shard.admit_prompt(display, content, self.tag()),
        }
    }

    fn tag(self) -> &'a str {
        match self {
            Self::User(_) | Self::Alias(_) => "typed",
            Self::Generated => "generated",
            Self::Delegation => "delegation",
            Self::McpPrompt => "mcp_prompt",
            Self::Scheduled => "scheduled",
            Self::Queue(tag, _) => tag,
            Self::Continuation => "continuation",
            Self::GoalContinuation => "goal_continuation",
            Self::ErrorResume => "error_resume",
            Self::InitialHook | Self::HookWake => "hook",
        }
    }
}

// Attempt data is published only after optional recovery has settled.
#[derive(Default)]
struct TurnCompletion<'a> {
    admitted_message: Option<String>,
    queued: Option<&'a deepseek_code_core::services::input_queue::QueueItem>,
    suggestion: Option<(
        deepseek_code_core::native_engine::suggestion::SuggestionCapture,
        deepseek_code_core::session_files::suggestion::SuggestionTurn,
    )>,
    // Keep the original print failure even if saving the transcript, finishing
    // the turn timer, or publishing the result also fails.
    stdout_failure: Option<crate::terminal_output::StdoutWriteFailed>,
    status: Option<deepseek_code_core::db::turn_repo::TurnStatus>,
    failure: Option<Value>,
    sdk_result: Option<Value>,
    requests: Vec<Value>,
}

impl TurnCompletion<'_> {
    fn remember_stdout_failure(&mut self, error: &anyhow::Error) {
        if let Some(failure) = error.downcast_ref::<crate::terminal_output::StdoutWriteFailed>() {
            self.stdout_failure.get_or_insert_with(|| failure.clone());
        }
    }
}

/// Fill the same SDK contract for completed attempts and setup/recovery errors.
/// The reply after the latest tool call, or the whole text when the turn
/// ended without one.
fn final_reply(text: &str, start: usize) -> &str {
    match text.get(start..).map(str::trim_start) {
        Some(reply) if !reply.trim().is_empty() => reply,
        _ => text,
    }
}

fn complete_sdk_result(payload: Option<Value>, cost: f64) -> Value {
    let mut result = json!({"type":"result", "result":"", "usage":{}, "num_turns":0,
        "permission_denials":[], "structured_output":null, "stop_reason":null,
        "uuid":uuid::Uuid::new_v4().to_string()});
    if let Some(Value::Object(mut fields)) = payload {
        // Only the durable turn measurement supplies the final usage map.
        fields.remove("usage");
        for (key, value) in fields {
            result[&key] = value;
        }
    }
    // This is a session total, read once after all attempts were persisted.
    result["total_cost_usd"] = json!(cost);
    result
}

fn merge_attempt_results(previous: Option<Value>, next: Option<Value>) -> Value {
    let previous = complete_sdk_result(previous, 0.0);
    let mut next = complete_sdk_result(next, 0.0);
    next["num_turns"] = json!(next["num_turns"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(previous["num_turns"].as_u64().unwrap_or(0)));
    let mut denials = previous["permission_denials"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    denials.extend(
        next["permission_denials"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    );
    next["permission_denials"] = json!(denials);
    next
}

impl Session {
    pub(crate) fn background_counts(&self) -> crate::background_commands::BackgroundCounts {
        let mut cached = self
            .background_counts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((session, counts)) = cached.as_ref() {
            if session == &self.id {
                return counts.clone();
            }
        }
        let counts = crate::background_commands::BackgroundCounts::start(
            self.paths.clone(),
            self.id.clone(),
        );
        *cached = Some((self.id.clone(), counts.clone()));
        counts
    }

    /// At handoff, include a shell that started after the last footer poll.
    pub(crate) async fn closing_shell_count(&self) -> usize {
        let (paths, id) = (self.paths.clone(), self.id.clone());
        tokio::task::spawn_blocking(move || {
            crate::background_commands::background_counts(&paths, &id)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| self.background_counts().current())
        .0
    }

    /// Remote Control channel for tool approvals and interrupts during turns.
    pub(crate) fn set_remote_relay(
        &self,
        relay: Option<deepseek_code_core::services::remote_control::Relay>,
    ) {
        *self.remote_relay.lock().unwrap() = relay;
    }

    pub(crate) fn remote_relay(
        &self,
    ) -> Option<deepseek_code_core::services::remote_control::Relay> {
        self.remote_relay.lock().unwrap().clone()
    }

    pub(crate) fn remote_interrupts(
        &self,
    ) -> deepseek_code_core::services::remote_control::Interrupts {
        self.remote_relay()
            .map(|relay| relay.interrupts())
            .unwrap_or_default()
    }

    pub(crate) async fn validate_sdk_mcp_servers(&self, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        // Initialization validates persisted names without starting any process.
        let path = self.paths.data_dir.join("mcp-servers.json");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let config: Value = serde_json::from_slice(&bytes)?;
                if let Some(servers) = config["mcpServers"].as_object() {
                    for (id, server) in servers {
                        let name = server["name"].as_str().unwrap_or(id);
                        anyhow::ensure!(
                            !names.iter().any(|entry| entry == id
                                || entry == name
                                || format!("sdk:{entry}") == *id),
                            "SDK MCP server conflicts with configured server: {name}"
                        );
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        for server in self.local_mcp()?.list_servers_full().await {
            anyhow::ensure!(
                !names.iter().any(|name| name == &server.config.name
                    || name == &server.config.id
                    || format!("sdk:{name}") == server.config.id),
                "SDK MCP server conflicts with configured server: {}",
                server.config.name
            );
        }
        Ok(())
    }

    pub(crate) async fn sdk_models(&self) -> Vec<Value> {
        let providers = self.providers.lock().await;
        let qualify = providers
            .list_providers()
            .iter()
            .filter(|provider| provider.enabled)
            .count()
            > 1;
        let mut models = Vec::new();
        for provider in providers
            .list_providers()
            .iter()
            .filter(|provider| provider.enabled)
        {
            for model in provider.models.iter().filter(|model| model.enabled) {
                let value = if qualify {
                    format!("{}::{}", provider.id, model.id)
                } else {
                    model.id.clone()
                };
                models.push(json!({"value":value,"displayName":model.name,
                    "description":format!("{} / {}",provider.name,model.name)}));
            }
        }
        models
    }

    /// Reference `system/init` message describing this session to SDK clients.
    pub(crate) async fn sdk_init_message(&self) -> Result<Value> {
        let mut tools = deepseek_code_core::tools::get_tool_definitions()
            .into_iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>();
        tools.extend(
            self.local_mcp()?
                .get_all_tools()
                .await
                .into_iter()
                .map(|tool| format!("mcp__{}__{}", tool.server_name, tool.name)),
        );
        // SDK-hosted servers are listed through the host; their names are already qualified.
        tools.extend(
            self.sdk_mcp
                .tools()
                .await?
                .into_iter()
                .map(|tool| tool.name),
        );
        let skills =
            crate::skill_commands::load_for_workspace(&self.paths, &self.workspace).await?;
        let commands = crate::skill_commands::catalog(&skills)
            .into_iter()
            .map(|(name, _)| name.trim_start_matches('/').to_owned())
            .collect::<Vec<_>>();
        let context = crate::services::context(&self.paths)?;
        let agents = deepseek_code_core::services::agents::list(&context)?
            .into_iter()
            .map(|agent| agent.id)
            .collect::<Vec<_>>();
        Ok(
            json!({"type":"system","subtype":"init","cwd":self.workspace,"session_id":self.id,"tools":tools,
            "mcp_servers":self.sdk_mcp_status().await,"model":self.binding_state().model,
            "permissionMode":crate::sdk_messages::reference_mode(self.permission_mode()),
            "slash_commands":commands,"agents":agents,"apiKeySource":"none",
            "version":env!("CARGO_PKG_VERSION"),"output_style":crate::display_commands::load(self)?.output_style,
            "uuid":uuid::Uuid::new_v4().to_string()}),
        )
    }

    /// Reference MCP server status entries: configured servers plus SDK-hosted ones.
    pub(crate) async fn sdk_mcp_status(&self) -> Vec<Value> {
        let configured = match &self.mcp { Some(manager) => manager.list_servers().await, None => Vec::new() };
        let mut servers = configured.into_iter().map(|server| {
            let status = if !server.enabled { "disabled" } else if server.running { "connected" } else if server.error.is_some() { "failed" } else { "pending" };
            let mut entry = json!({"name":server.name,"status":status,"config":{"type":server.transport_type,"command":server.command,"args":server.args}});
            if let Some(error) = server.error { entry["error"] = json!(error); }
            entry
        }).collect::<Vec<_>>();
        servers.extend(self.sdk_mcp.names().into_iter().map(
            |name| json!({"name":name,"status":"connected","config":{"type":"sdk","name":name}}),
        ));
        servers
    }

    pub(crate) async fn sdk_resolve_model(
        &self,
        name: &str,
    ) -> Result<deepseek_code_core::native_engine::provider_manager::ResolvedProvider> {
        let providers = self.providers.lock().await;
        let state = self.binding_state();
        let (provider, model) = name.split_once("::").unwrap_or((&state.provider_id, name));
        providers
            .resolve_selected(provider, model)
            .context("SDK agent model is not configured")
    }

    pub(crate) async fn sdk_agent_model(
        &self,
        name: &str,
    ) -> Result<deepseek_code_core::native_engine::runtime_agents::AgentModel> {
        let resolved = self.sdk_resolve_model(name).await?;
        Ok(
            deepseek_code_core::native_engine::runtime_agents::AgentModel {
                provider_id: resolved.provider.id,
                model: name
                    .split_once("::")
                    .map_or(name, |(_, model)| model)
                    .to_owned(),
            },
        )
    }

    pub(crate) async fn sdk_set_model(&mut self, name: &str) -> Result<()> {
        let state = self.binding_state();
        let (provider, model) = name.split_once("::").unwrap_or((&state.provider_id, name));
        if provider != self.binding_state().provider_id && self.has_saved_providers {
            let paths = self.paths.clone();
            let selection = crate::interactive_config::select(&paths, provider, model)?;
            return self.switch(&paths, selection).await;
        }
        let providers = self.providers.lock().await;
        let resolved = providers
            .resolve_selected(provider, model)
            .context("SDK model is not configured")?;
        let selection = Selection {
            providers: providers.list_providers().to_vec(),
            provider_id: resolved.provider.id,
            model: model.to_owned(),
        };
        drop(providers);
        let paths = self.paths.clone();
        // This selection reuses the manager's provider entries.
        let startup_provider = self.startup_provider.clone();
        self.switch(&paths, selection).await?;
        self.startup_provider = startup_provider;
        Ok(())
    }
    pub fn runtime_status_source(
        &self,
    ) -> deepseek_code_core::services::runtime_status::RuntimeSource {
        deepseek_code_core::services::runtime_status::RuntimeSource {
            mcp: self.mcp.clone(),
            mcp_ready: self.mcp_ready.clone(),
            workspace: self.workspace.clone(),
            data_dir: self.paths.data_dir.clone(),
        }
    }

    pub(crate) fn owns_startup_transport(&self) -> bool {
        self.startup_provider.as_ref().is_some_and(|startup| startup.id == self.binding_state().provider_id)
    }

    /// Only the frontend that admitted these launch arguments may apply their
    /// per-request overrides. Worker turn arguments already belong to a validated admission.
    pub(crate) fn admitted_launch_options<'a>(&self, cli: &'a Cli) -> Option<&'a Cli> {
        self.admits_launch_options().then_some(cli)
    }

    fn admits_launch_options(&self) -> bool {
        self.owns_startup_transport()
            || self.coordination_mode == crate::local_coordination::RegistrationMode::HostOwned
    }

    pub(crate) async fn use_worker_binding(&mut self, binding: &deepseek_code_core::native_engine::session_binding::SessionBinding) -> Result<()> {
        binding.track_session(self.selected_session()?);
        self.binding = binding.initialized()?;
        if !self.binding_state().observation_only {
            self.real_providers = Some(self.binding_state().providers.clone());
        }
        self.providers.lock().await.binding = binding.clone();
        Ok(())
    }

    pub(crate) fn selected_session(&self) -> Result<deepseek_code_core::db::session_store::SessionDb> {
        self.binding.selected_session(&self.id)
    }

    pub(crate) fn binding_state(&self) -> Arc<deepseek_code_core::native_engine::session_binding::BindingSnapshot> {
        self.binding.snapshot()
    }

    pub async fn selected_provider(
        &self,
    ) -> Result<deepseek_code_core::native_engine::provider_manager::ResolvedProvider> {
        self.binding.resolve(None)
            .context("Selected provider/model is unavailable")
    }

    /// Independent managed children freeze the parent's effective selection at launch.
    pub(crate) async fn launch_provider(&self) -> Result<deepseek_code_core::native_engine::provider_manager::ResolvedProvider> {
        let provider = self.selected_provider().await?;
        provider.ensure_current()?;
        Ok(provider)
    }

    pub(crate) async fn refresh_binding(&mut self) -> Result<()> {
        let local = self.binding_state();
        let row = self.store.db.observed_binding(&self.id)?;
        if row.generation != local.generation || local.observation_only {
            let state = crate::worker_binding::observe(
                &self.paths,
                &self.store.db,
                &self.id,
                (*local).clone(),
            )
            .await?;
            self.binding.restore(state)?;
            self.startup_provider = None;
        }
        Ok(())
    }

    pub(crate) fn admit_launch_prompt(&self, prompt: &mut String, single: bool) -> Result<()> {
        if self.launch_binding_rejected {
            prompt.clear();
            let message = "Session binding changed before admission; using the current binding. The requested change did not apply (stale generation or pending switch). The launch prompt was not sent.";
            anyhow::ensure!(!single, "{message}");
            eprintln!("{message}");
        }
        Ok(())
    }

    async fn publish_selection(
        &mut self,
        mut next: deepseek_code_core::native_engine::session_binding::BindingSnapshot,
        picker_effort: Option<Option<&str>>,
    ) -> Result<()> {
        let expected = self.binding_state().generation;
        if !crate::worker_binding::commit(
            &self.paths.data_dir,
            &self.store.db,
            &self.id,
            expected,
            &mut next,
            &self.binding_requester,
            picker_effort,
        )
        .await?
        {
            self.startup_provider = None;
            self.binding.restore(next).context("Provider change did not apply; the binding changed again during refresh")?;
            anyhow::bail!("Provider binding changed or is pending; refreshed the current selection. Retry the command.");
        }
        self.binding.install(next)
    }

    pub(crate) async fn refresh_model_context(
        &mut self,
        provider_id: &str,
        model_id: &str,
        context_window: Option<u32>,
    ) -> Result<()> {
        let state = self.binding_state();
        if state.observation_only || state.provider_id != provider_id || state.model != model_id {
            return Ok(());
        }
        // Keep this session's other model overrides when publishing to the worker.
        let mut next = (*state).clone();
        let model = next
            .providers
            .iter_mut()
            .find(|p| p.id == provider_id)
            .and_then(|p| p.models.iter_mut().find(|m| m.id == model_id))
            .context("Selected model missing")?;
        if model.context_window != context_window {
            model.context_window = context_window;
            self.publish_selection(next, None).await?;
            self.real_providers = Some(self.binding_state().providers.clone());
        }
        Ok(())
    }

    pub async fn set_fast(&mut self, enabled: bool) -> Result<()> {
        let state = self.binding.read().context("Missing session binding")?;
        anyhow::ensure!(
            !state.observation_only,
            "Explicitly select a provider before changing fast mode"
        );
        let mut next = (*state).clone();
        let provider = next
            .providers
            .iter_mut()
            .find(|p| p.id == next.provider_id)
            .context("Selected provider missing")?;
        let selected =
            deepseek_code_core::native_engine::provider_manager::resolve_model_selection(
                &provider.models,
                &next.model,
            )
            .context("Selected model missing")?;
        if selected.fast == enabled {
            // The eligibility check may have yielded to a competing frontend.
            self.refresh_binding().await?;
            anyhow::ensure!(
                self.binding_state().generation == state.generation,
                "Provider binding changed; retry fast mode"
            );
            return Ok(());
        }
        provider
            .models
            .iter_mut()
            .find(|m| m.id == selected.id)
            .context("Selected model missing")?
            .fast = enabled;
        self.publish_selection(next, None).await
    }

    pub async fn reload_plugins(&self) -> Result<()> {
        if !self.uses_worker() && self.mcp_ready.get().is_none() {
            return mcp_owner::reload_plugin_metadata(&self.paths, &self.workspace);
        }
        self.apply_plugin_operation(McpOp::ReloadPlugins).await
    }

    pub(crate) async fn apply_plugin_operation(&self, op: McpOp) -> Result<()> {
        let McpResult::Reloaded { notices } = self.mcp_call(op).await? else {
            bail!("Unexpected MCP plugin reload reply");
        };
        for (id, action) in notices {
            crate::compaction::notice(&format!("MCP: {id} {action}"));
        }
        Ok(())
    }

    pub async fn context_window(&self) -> Option<u32> {
        self.providers
            .lock()
            .await
            .resolve_selected(&self.binding_state().provider_id, &self.binding_state().model)
            .and_then(|resolved| resolved.model.context_window)
    }
    pub async fn open(
        cli: &Cli,
        paths: &RuntimePaths,
        selection: Selection,
        resumed_id: Option<&str>,
    ) -> Result<Self> {
        let session = Self::open_with_registration(
            cli,
            paths,
            selection,
            resumed_id,
            crate::local_coordination::RegistrationMode::Automatic,
            None,
        )
        .await?;
        Ok(session)
    }

    /// Open a session and register it according to `mode`.
    ///
    /// A persistent worker host owns its session's only incarnation, so its
    /// `Session` opens with [`crate::local_coordination::RegistrationMode::HostOwned`]
    /// while the host guard registered at startup stands for it.
    pub(crate) async fn open_with_registration(
        cli: &Cli,
        paths: &RuntimePaths,
        selection: Selection,
        resumed_id: Option<&str>,
        mode: crate::local_coordination::RegistrationMode,
        host_binding: Option<&deepseek_code_core::native_engine::session_binding::SessionBinding>,
    ) -> Result<Self> {
        Self::open_with_registration_inner(
            cli,
            paths,
            selection,
            resumed_id,
            mode,
            host_binding,
            false,
            McpHost::Local,
        )
        .await
    }

    /// Interactive startup may open a saved session whose directory is gone.
    pub(crate) async fn open_interactive(
        cli: &Cli,
        paths: &RuntimePaths,
        selection: Selection,
        resumed_id: Option<&str>,
    ) -> Result<Self> {
        Self::open_with_registration_inner(
            cli,
            paths,
            selection,
            resumed_id,
            crate::local_coordination::RegistrationMode::Automatic,
            None,
            !cli.fork_session,
            McpHost::RemoteWorker,
        )
        .await
    }

    pub(crate) async fn open_with_registration_inner(
        cli: &Cli,
        paths: &RuntimePaths,
        mut selection: Selection,
        resumed_id: Option<&str>,
        mode: crate::local_coordination::RegistrationMode,
        host_binding: Option<&deepseek_code_core::native_engine::session_binding::SessionBinding>,
        allow_missing_workspace: bool,
        host: McpHost<'_>,
    ) -> Result<Self> {
        anyhow::ensure!(
            !cli.fork_session || resumed_id.is_some(),
            "--fork-session requires --resume or --continue"
        );
        let launch_rules = crate::launch_permissions::rules(cli)?;
        let request_launch = RequestLaunch::try_from(cli)?;
        deepseek_code_core::config::OrchestrationConfig::init_global()?;
        let db = paths.open_database()?;
        let store = SessionStore::new(db.clone());
        let mut missing_workspace = None;
        let mut resumed_row = None;
        let id = if let Some(id) = resumed_id {
            if allow_missing_workspace {
                let (_, row, workspace) = store
                    .db
                    .resume_code_for_inspection(id)
                    .map_err(|error| crate::session_trust::diagnose(&store.db, paths, id, error))?;
                if let deepseek_code_core::db::session_store::ResumedWorkspace::Missing {
                    path,
                    missing_path,
                    reason,
                } = workspace
                {
                    anyhow::ensure!(
                        !cli.fork_session,
                        "--fork-session requires an existing workspace directory"
                    );
                    missing_workspace = Some(MissingWorkspace {
                        path,
                        missing_path,
                        reason,
                    });
                }
                resumed_row = Some(row);
            } else {
                store
                    .resume(id)
                    .map_err(|error| crate::session_trust::diagnose(&store.db, paths, id, error))?;
            }
            id.to_owned()
        } else {
            store
                .create_with_id(
                    &std::env::current_dir()?,
                    &selection.model,
                    &selection.provider_id,
                    &cli.session_id
                        .clone()
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                )
                .context("Creating CLI session")?
        };
        if resumed_id.is_none() && cli.effort.is_none() {
            use deepseek_code_core::db::session_store::settings::{Preferences, PREFERENCES};
            if let Some(effort) = crate::config::default_effort(paths)? {
                let prefs = Preferences { effort: Some(effort), ..Default::default() };
                store.db.open_session(&id)?.repository().set_preference(PREFERENCES, Some(&prefs))?;
            }
        }
        let id = if cli.fork_session {
            store.fork(&id)?
        } else {
            id
        };
        if missing_workspace.is_none() {
            store
                .db
                .set_request_recording_policy(&id, cli.record_requests, cli.full_access)?;
        }
        let internal_worker = deepseek_code_core::services::background_sessions::worker_directory(
            &paths.data_dir,
            &id,
        )?
        .is_some();
        let auto_route = if missing_workspace.is_some() {
            false
        } else if internal_worker {
            std::env::var("DEEPSEEK_CODE_WORKER_AUTO_ROUTE").as_deref() == Ok("true")
        } else {
            cli.auto_route
        };
        // Compare after config::select resolves qualification, aliases and [1m].
        let workflow_snapshot = cli
            .worker_model_snapshot
            .as_deref()
            .and_then(|s| s.split_once("::"))
            == Some((selection.provider_id.as_str(), selection.model.as_str()));
        if host_binding.is_none() && (internal_worker || workflow_snapshot) {
            selection.apply_worker_model_snapshot(workflow_snapshot)?;
        }
        let selected = store.db.open_session(&id)?;
        // The role is durable per session; an explicit --role on a resume
        // updates it, otherwise the stored role is kept. A missing directory
        // is read-only, so its session row is never changed.
        if let Some(role) = cli.role {
            if missing_workspace.is_none() {
                deepseek_code_core::super_agent::role::set(&selected, &id, role.into())?;
            }
        }
        let workspace = match missing_workspace.as_ref() {
            Some(missing) => missing.path.clone(),
            None => store
                .workspace(&id, &paths.data_dir.join("data/workspaces"))
                .map_err(|error| crate::session_trust::diagnose(&store.db, paths, &id, error))?,
        };
        let permissions = runtime::default_permissions();
        permissions
            .set_plan_launch_permissions(cli.allow_dangerously_skip_permissions, cli.full_access);
        let loaded = if missing_workspace.is_some() {
            deepseek_code_core::services::permission_updates::LoadedPermissions::default()
        } else {
            deepseek_code_core::services::permission_updates::load_settings(
                &paths.data_dir,
                &workspace,
                true,
            )?
        };
        // A fresh session has the role just chosen by its launcher. Only a
        // resumed session without an explicit role needs a shard read.
        let router = missing_workspace.is_none()
            && match cli.role {
                Some(role) => matches!(role, crate::args::RoleArg::Router),
                None if resumed_id.is_some() => {
                    deepseek_code_core::super_agent::role::load(&selected, &id)?.is_router()
                }
                None => false,
            };
        let (flags, router_mode) = if router {
            permissions.configure_router(selected.clone(), launch_rules.clone())?
        } else {
            (launch_rules.clone(), None)
        };
        loaded.apply(&permissions, &id, flags)?;
        if missing_workspace.is_none() {
            if let Some(crate::args::Commands::Agent { agent_type, .. }) = &cli.command {
                let definition = deepseek_code_core::services::agents::resolve(
                    &crate::services::context(paths)?,
                    agent_type,
                )?;
                deepseek_code_core::services::agents::bind(&store.db, &id, &definition)?;
            }
        }
        let selected_mode = match cli.permission_mode {
            PermissionModeArg::Ask => PermissionMode::AskPermissions,
            PermissionModeArg::AcceptEdits => PermissionMode::AcceptEdits,
            PermissionModeArg::Plan => PermissionMode::PlanMode,
            PermissionModeArg::Bypass => PermissionMode::BypassPermissions,
            PermissionModeArg::DontAsk => PermissionMode::DontAsk,
            PermissionModeArg::Auto => PermissionMode::Auto,
        };
        // A default launch must not overwrite the stored mode of a resumed
        // session; only flags that change authority explicitly do.
        let explicit_mode = cli.permission_mode_explicit
            || cli.dangerously_skip_permissions
            || cli.full_access;
        // Clear what exited processes left behind, so a crash cannot block this resume.
        let settled = if internal_worker || missing_workspace.is_some() {
            None
        } else {
            deepseek_code_core::services::session_worker::settle_session(&paths.data_dir, &id).ok()
        };
        // A direct print/json run leaves no worker job; settle its abandoned turn
        // so the resumed screen reports an interruption instead of a live turn.
        if resumed_id.is_some() && !internal_worker && missing_workspace.is_none() {
            let interrupted = settle_abandoned_turns(paths, &store, &id);
            if !interrupted.is_empty() {
                eprintln!(
                    "Recovered interrupted turn state; the previous request was not replayed and will not be rerun automatically."
                );
            }
        }
        let active_job = if internal_worker || missing_workspace.is_some() {
            None
        } else if let Some(settled) = settled {
            settled.active
        } else {
            deepseek_code_core::services::background_sessions::executing_in(&paths.data_dir, &id)?
                .into_iter()
                .find(|job| {
                    job.session_id == id
                        && matches!(job.status.as_str(), "starting" | "running" | "unresponsive")
                })
        };
        if let Some(job) = &active_job {
            anyhow::ensure!(cli.allowed_tools.is_empty() && cli.disallowed_tools.is_empty(), "This session has active background work; attach without launch tool rules, or stop the worker before changing them");
            anyhow::ensure!(!explicit_mode, "This session has active background work; resume without an explicit permission mode and use /tasks attach {} to change its mode", job.id);
        }
        let selected_mode = if missing_workspace.is_some() {
            PermissionMode::AskPermissions
        } else if explicit_mode {
            selected_mode
        } else {
            match router_mode {
                Some(mode) => Some(mode),
                None => {
                    deepseek_code_core::services::session_permission_mode::load(&selected, &id)?
                }
            }
                .filter(|mode| *mode != PermissionMode::BypassPermissions)
                .unwrap_or(selected_mode)
        };
        if missing_workspace.is_none() && selected_mode == PermissionMode::Auto {
            let provider = selection
                .providers
                .iter()
                .find(|p| p.id == selection.provider_id)
                .context("Main provider unavailable")?;
            let model =
                deepseek_code_core::native_engine::provider_manager::resolve_model_selection(
                    &provider.models,
                    &selection.model,
                )
                .context("Main model unavailable")?;
            let configured = deepseek_code_core::native_engine::auto_permissions::configured(
                &crate::services::context(paths)?,
                &deepseek_code_core::native_engine::provider_manager::ResolvedProvider {
                    provider: provider.clone(),
                    model,
                },
            );
            if let Err(error) = configured {
                // Auto is deterministic for known local work and only needs the
                // classifier for unknown tools. Keep the mode usable and let
                // those tools fall back to manual approval instead.
                eprintln!(
                    "Auto classifier is unavailable ({error:#}); unknown tools will require manual approval."
                );
            }
        }
        if missing_workspace.is_none() {
            if active_job.is_some() || router {
                permissions.set_mode(selected_mode);
            } else {
                deepseek_code_core::services::session_permission_mode::set(
                    &selected,
                    &id,
                    &permissions,
                    selected_mode,
                )?;
            }
        }
        if router && resumed_id.is_none() {
            permissions.own_router_policy(&selected, &Arc::new(selected.acquire_execution()?))?;
        }
        let binding_requester = uuid::Uuid::new_v4().to_string();
        let mut launch_binding_rejected = false;
        let mut took_launch_selection = false;
        // The launch selection is a real provider catalog even when the
        // workspace is missing; the display snapshot below mutates only a clone.
        let launch_providers = selection.providers.clone();
        let display_only = missing_workspace.as_ref().map(|_| {
            let saved = resumed_row.as_ref();
            let provider_id = saved
                .and_then(|row| row.provider.clone())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| selection.provider_id.clone());
            let model = saved
                .and_then(|row| row.model.clone())
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| selection.model.clone());
            crate::worker_binding::display_snapshot(
                selection.providers.clone(),
                &provider_id,
                &model,
            )
        });
        let binding = if let Some(state) = display_only {
            let binding =
                deepseek_code_core::native_engine::session_binding::SessionBinding::default();
            binding.install(state)?;
            binding
        } else {
            match host_binding {
                Some(binding) => binding.clone(),
                None => {
                    let mut snapshot = crate::worker_binding::snapshot(paths, selection, true)?;
                    let admitted = internal_worker
                        .then(|| {
                            std::env::var(
                                deepseek_code_core::services::background_sessions::WORKER_GENERATION_ENV,
                            )
                            .ok()
                        })
                        .flatten();
                    if let Some(admitted) = admitted {
                        // This foreground execution is part of its submitting session.
                        // Starting the single-turn process must not change its binding.
                        let (owner, version) = admitted
                            .split_once(':')
                            .context("Invalid worker generation")?;
                        anyhow::ensure!(owner == id, "Worker generation belongs to another session");
                        snapshot.generation = version.parse()?;
                        let admitted = store.db.observed_binding(&id)?;
                        anyhow::ensure!(
                            admitted.generation == snapshot.generation
                                && admitted.pending.is_none()
                                && admitted.provider == snapshot.provider_id
                                && admitted.model == snapshot.model,
                            "One-shot admission no longer owns this binding"
                        );
                    } else if internal_worker || mode == crate::local_coordination::RegistrationMode::HostOwned {
                        snapshot = crate::worker_binding::observe_worker(paths, &store.db, &id, None, || Ok(snapshot)).await?;
                    } else {
                        if cli.observes_binding(resumed_id.is_some()) {
                            snapshot = crate::worker_binding::observe(paths, &store.db, &id, snapshot).await?;
                            if cli.binding_generation.is_some_and(|generation| generation != snapshot.generation) {
                                eprintln!("Session binding changed before admission; using the current binding.");
                            }
                        } else {
                            let expected = if resumed_id.is_some() && !cli.fork_session {
                                cli.observed_generation.unwrap_or(0)
                            } else {
                                0
                            };
                            took_launch_selection = crate::worker_binding::commit(
                                &paths.data_dir,
                                &store.db,
                                &id,
                                expected,
                                &mut snapshot,
                                &binding_requester,
                                None,
                            )
                            .await?;
                            launch_binding_rejected = !took_launch_selection;
                        }
                    }
                    let binding =
                        deepseek_code_core::native_engine::session_binding::SessionBinding::default();
                    binding.install(snapshot)?;
                    binding
                }
            }
        };
        let store = SessionStore::new(Arc::new(selected.scoped_stores()));
        binding.track_session(selected);
        let mut manager =
            ProviderManager::in_memory(Vec::new(), paths.layout().config_file("providers.json"));
        manager.binding = binding.clone();

        let providers = Arc::new(Mutex::new(manager));
        let (mcp, mcp_ready, mcp_gate) = match host {
            McpHost::Local => (Some(Arc::new(McpServerManager::new(paths.data_dir.join("mcp-servers.json")))), Arc::default(), Arc::default()),
            McpHost::RemoteWorker => (None, Arc::default(), Arc::default()),
            McpHost::Resident(worker) => (Some(worker.manager.clone()), worker.ready.clone(), worker.gate.clone()),
        };
        let ide = Arc::new(deepseek_code_core::services::ide::IdeClient::default());
        let sdk_mcp = Arc::new(deepseek_code_core::mcp::sdk::Runtime::default());
        let engine = runtime::create_engine(
            paths,
            db,
            providers.clone(),
            permissions.clone(),
            Arc::new(FileCache::new()),
        );
        let engine = match &mcp {
            Some(manager) => engine.with_mcp_registry(Arc::new(McpToolRegistry::new(manager.clone()).with_ide(ide.clone()).with_sdk(sdk_mcp.clone()))),
            None => engine,
        }
        .with_skills_manager(Arc::new(Mutex::new(
            deepseek_code_core::skills::SkillsManager::with_path(paths.data_dir.join("skills")),
        )))
        // One in-process monitor per executing session. Utility subcommands
        // never open a Session and therefore never sample. A missing directory
        // is not sampled on disk; a later writable resume updates the path.
        .with_resource_monitor(ResourceMonitor::start(
            ResourceMonitorConfig::load(&paths.data_dir),
            if missing_workspace.is_some() {
                paths.data_dir.clone()
            } else {
                workspace.clone()
            },
            paths.data_dir.clone(),
        ));
        // Registration is a separate step: it waits until startup options chose
        // the final workspace, so a failed startup publishes no incarnation.
        let binding = binding.initialized()?;
        let real_providers = Some(if missing_workspace.is_some() {
            launch_providers
        } else {
            binding.snapshot().providers.clone()
        });
        let startup_provider=took_launch_selection.then(|| crate::config::StartupProvider::new(&binding.snapshot().provider_id,cli));
        Ok(Self {
            binding_requester,
            request_launch: std::sync::Mutex::new(request_launch),
            launch_binding_rejected,
            waiting_for_continue: std::sync::atomic::AtomicBool::new(resumed_id.is_some()),
            replayed_peer_notices: Default::default(),
            run_model_requests: Default::default(),
            defer_json_result: Default::default(),
            pending_json_result: Default::default(),
            background_counts: Default::default(),
            binding,
            idle_launch: None,
            pending_suggestion: Default::default(),
            initial_hook_message: None,
            pending_initial_prompt: None,
            permissions,
            launch_tool_rules: launch_rules,
            ide,
            paths: paths.clone(),
            id,
            store,
            engine,
            mcp,
            mcp_ready,
            mcp_gate,
            mcp_client: Default::default(),
            extension_watch: Mutex::new(None),
            startup_provider,
            has_saved_providers: paths.layout().config_file("config.json").is_file()
                || paths.layout().config_file("providers.json").is_file(),
            real_providers,
            providers,
            workspace,
            missing_workspace,
            auto_route,
            bypass_available: cli.allow_dangerously_skip_permissions,
            full_access: cli.full_access,
            sdk_permissions: None,
            sdk_interrupt: None,
            sdk_content: None,
            sdk_steered_replays: Default::default(),
            sdk_overrides: Default::default(),
            sdk_hooks: None,
            sdk_mcp,
            sdk_mcp_transport: None,
            lifecycle_owned: false,
            host_lifecycle_owned: false,
            remote_relay: Default::default(),
            coordination: None,
            coordination_context: None,
            coordination_mode: mode,
        })
    }

    pub async fn switch(&mut self, paths: &RuntimePaths, selection: Selection) -> Result<()> {
        self.ensure_writable_workspace("switching providers")?;
        self.switch_with_effort(paths, Some(selection), None).await
    }

    pub(crate) async fn switch_with_effort(&mut self, paths: &RuntimePaths, selection: Option<Selection>,
        effort: Option<Option<&str>>) -> Result<()> {
        self.ensure_writable_workspace("switching providers")?;
        let Some(selection) = selection else {
            return self.publish_selection((*self.binding_state()).clone(), effort).await;
        };
        let mut state = crate::worker_binding::snapshot(paths, selection, false)?;
        let frontend = self.coordination_mode == crate::local_coordination::RegistrationMode::Automatic;
        if frontend {
            self.publish_selection(state, effort).await?;
        } else {
            state.generation = self.binding.read().map_or(0, |s| s.generation);
            self.binding.install(state)?;
        }
        self.has_saved_providers |= paths.layout().config_file("config.json").is_file()
            || paths.layout().config_file("providers.json").is_file();
        self.real_providers = Some(self.binding_state().providers.clone());
        self.startup_provider = None;
        self.auto_route = false;
        Ok(())
    }

    /// A non-SDK interactive host owns lifecycle hooks even while it inspects a
    /// missing directory. `lifecycle_owned` stays false so no hook runs against
    /// that directory, but a later writable resume restores SessionStart.
    pub(crate) fn remember_lifecycle_host(&mut self) {
        self.host_lifecycle_owned = true;
    }

    pub async fn start_hooks(&mut self, source: &str) -> Result<()> {
        self.ensure_writable_workspace("SessionStart hooks")?;
        if self.lifecycle_owned {
            return Ok(());
        }
        if !self.prepare_start_hooks(&self.id, &self.workspace).await? {
            return Ok(());
        }
        self.start_prepared_hooks(source).await
    }

    /// Decide whether this host owns the lifecycle for `id`, and that the hook
    /// configuration for `workspace` can be read.
    ///
    /// A resume or clear runs this against the target before it commits, so a
    /// failure leaves the current conversation and its incarnation untouched.
    async fn prepare_start_hooks(&self, id: &str, workspace: &std::path::Path) -> Result<bool> {
        use deepseek_code_core::services::session_hooks;
        let context = self.hook_service_context();
        if !session_hooks::owns_lifecycle(&context, id)? {
            return Ok(false);
        }
        deepseek_code_core::services::lifecycle_events::check_configuration(
            &context, workspace, id,
        )
        .await?;
        Ok(true)
    }

    /// Run SessionStart hooks for the committed conversation.
    ///
    /// Called only after the preflight succeeded, so a hook failure is a
    /// diagnostic rather than a session failure: the committed identity and its
    /// registry row stay valid. Initial startup keeps the returned cancellation
    /// so an interrupted first hook still fails the launch.
    async fn start_prepared_hooks(&mut self, source: &str) -> Result<()> {
        use deepseek_code_core::services::session_hooks;
        self.lifecycle_owned = true;
        self.host_lifecycle_owned = true;
        let context = self.hook_service_context();
        let state = self.binding_state();
        let outcome = tokio::select! {
            result = crate::hook_progress::during(&self.id, true, session_hooks::start_with_output(&context, &self.workspace, &self.id, source, &state.model)) => result,
            _ = crate::signals::interrupted() => anyhow::bail!("SessionStart hooks interrupted"),
            _ = deepseek_code_core::services::background_sessions::wait_for_cancellation() => anyhow::bail!("SessionStart hooks cancelled"),
        };
        match outcome {
            Ok(outcome) => {
                self.initial_hook_message = outcome.initial_user_message;
                for warning in outcome.warnings {
                    eprintln!("Hook: {warning}");
                }
            }
            Err(error) => eprintln!("SessionStart hook: {error:#}"),
        }
        Ok(())
    }

    /// Run the already-preflighted hooks after a committed switch.
    ///
    /// The conversation and its registry incarnation are already committed, so a
    /// cancellation here is one bounded diagnostic: the caller still returns the
    /// successful switch instead of an error the switch could not undo.
    async fn finish_committed_start_hooks(&mut self, source: &str) {
        if let Err(error) = self.start_prepared_hooks(source).await {
            eprintln!("SessionStart hook: {error:#}");
        }
    }

    pub async fn end_hooks(&mut self, reason: &str) {
        if !std::mem::take(&mut self.lifecycle_owned) {
            return;
        }
        self.binding.close_model_transport(&self.id);
        let context = self.hook_service_context();
        for warning in crate::hook_progress::during(
            &self.id,
            true,
            deepseek_code_core::services::session_hooks::end(
                &context,
                &self.workspace,
                &self.id,
                reason,
                deepseek_code_core::services::session_hooks::end_timeout(),
            ),
        )
        .await
        {
            eprintln!("Hook: {warning}");
        }
    }

    pub(crate) fn hook_service_context(&self) -> deepseek_code_core::services::ServiceContext {
        deepseek_code_core::services::ServiceContext {
            paths: self.paths.clone(),
            db: self.store.db.clone(),
            credentials: Arc::new(deepseek_code_core::services::EnvironmentCredentials),
        }
    }

    pub(crate) fn set_session_system_prompt(&mut self, prompt: String) -> Result<()> {
        self.selected_session()?
            .repository()
            .set_preference(
                deepseek_code_core::db::session_store::settings::EXTRA_SYSTEM_PROMPT,
                Some(&prompt),
            )
    }

    pub(crate) fn session_system_prompt(&self) -> Result<Option<String>> {
        self.selected_session()?.repository().preference(
            deepseek_code_core::db::session_store::settings::EXTRA_SYSTEM_PROMPT,
        )
    }

    pub(crate) fn set_pending_initial_prompt(&mut self, prompt: String) {
        self.pending_initial_prompt = Some((self.id.clone(), prompt));
    }

    pub(crate) fn take_pending_initial_prompt(&mut self) -> Option<String> {
        self.pending_initial_prompt
            .take()
            .filter(|(id, _)| id == &self.id)
            .map(|(_, prompt)| prompt)
    }

    pub async fn clear(&mut self) -> Result<String> {
        self.ensure_writable_workspace("/clear")?;
        self.refresh_binding().await?;
        let id = uuid::Uuid::new_v4().to_string();
        // Everything fallible runs before the commit: the target hooks are
        // preflighted while the old conversation still owns the lifecycle.
        let configuration = if self.lifecycle_owned {
            let context = self.hook_service_context();
            Some(deepseek_code_core::services::lifecycle_events::prepare_new_configuration(
                &context, &self.workspace,
            )?)
        } else {
            None
        };
        // Read under the old id, before the commit below.
        let mut state = (*self.binding.read().context("Missing session binding")?).clone();
        let next=self.selected_session()?.clear_with_provider(&id, &state, configuration.as_ref()).context("Clear did not apply")?;
        state.generation=1;
        let target=deepseek_code_core::native_engine::session_binding::SessionBinding::default();
        let policy=self.store.db.request_recording_policy(&self.id);
        if let Some(policy)=policy { next.set_recording_policy(policy); }
        let next_store = SessionStore::new(Arc::new(next.scoped_stores()));
        target.track_session(next);
        target.install(state)?;
        self.reset_local_mcp().await?;
        self.end_hooks("clear").await;
        self.binding = target.initialized()?;
        self.real_providers = Some(self.binding_state().providers.clone());
        self.providers.lock().await.binding = target;
        self.store = next_store;
        self.id = id.clone();
        self.waiting_for_continue
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.replace_coordination().await;
        if configuration.is_some() {
            self.finish_committed_start_hooks("clear").await;
        }
        Ok(id)
    }

    fn prepare_resumed_binding(
        &self,
        shard: &deepseek_code_core::db::session_store::SessionDb,
        state: deepseek_code_core::native_engine::session_binding::BindingSnapshot,
    ) -> Result<deepseek_code_core::native_engine::session_binding::ActiveBinding> {
        let target = if self.id == shard.id() && !self.is_missing_workspace() {
            (*self.binding).clone()
        } else {
            Default::default()
        };
        target.track_session(shard.clone());
        target.restore(state)?;
        target.initialized()
    }

    /// Validate the project and provider before replacing the current session.
    pub async fn resume_saved(&mut self, paths: &RuntimePaths, id: &str) -> Result<()> {
        let (shard, saved, inspection) = self
            .store
            .db
            .resume_code_for_inspection(id)
            .map_err(|error| crate::session_trust::diagnose(&self.store.db, paths, id, error))?;
        match inspection {
            deepseek_code_core::db::session_store::ResumedWorkspace::Available(workspace) => {
                self.resume_saved_available(paths, id, shard, saved, workspace)
                    .await
            }
            deepseek_code_core::db::session_store::ResumedWorkspace::Missing {
                path,
                missing_path,
                reason,
            } => {
                self.resume_saved_missing(paths, id, shard, saved, path, missing_path, reason)
                    .await
            }
        }
    }

    async fn resume_saved_available(
        &mut self,
        paths: &RuntimePaths,
        id: &str,
        shard: deepseek_code_core::db::session_store::SessionDb,
        saved: deepseek_code_core::db::conversation_repo::ConversationRow,
        workspace: std::path::PathBuf,
    ) -> Result<()> {
        let model = saved.model.context("Saved session has no model")?;
        let provider_id = saved.provider.context("Saved session has no provider")?;
        let row = shard.observe_provider()?;
        let state = self.binding_state();
        let display_only = self.is_missing_workspace() || state.observation_only;
        let changing_provider = provider_id != state.provider_id;
        // A display snapshot may contain a force-enabled provider or a synthetic
        // empty-URL placeholder. It must never become a writable binding: reload
        // the saved catalog, or resolve from providers that were genuinely
        // writable, and validate the saved selection against that catalog.
        let reload_catalog = changing_provider
            || (id != self.id && self.has_saved_providers)
            || (display_only && self.has_saved_providers);
        let candidate = if let Some(live) = crate::worker_binding::resident(paths, id, &row).await? {
            live
        } else {
            let selected = if reload_catalog {
                let current = self.selected_provider().await?;
                crate::interactive_config::select_saved(paths, &provider_id, &model,
                    self.startup_provider.as_ref().map(|owner| (owner, &current.provider)))
                    .context("Saved provider/model is unavailable; current session retained")?
            } else if display_only {
                let providers = match self.real_providers.clone() {
                    Some(providers) => providers,
                    None => crate::interactive_config::select_saved(paths, &provider_id, &model, None)
                        .context("Saved provider/model is unavailable; current session retained")?
                        .providers,
                };
                writable_selection(providers, &provider_id, &model)
                    .context("Saved provider/model is unavailable; current session retained")?
            } else {
                Selection { providers: state.providers.clone(), provider_id, model }
            };
            crate::worker_binding::snapshot(paths, selected, self.owns_startup_transport() && !changing_provider)?
        };
        let lifecycle_owned = self.host_lifecycle_owned || self.lifecycle_owned;
        // As in the reference CLI, the resumed conversation keeps the mode in use.
        let mode = self.permissions.get_mode();
        // Everything fallible runs before the commit. The target's permission
        // write used to run after self.id changed, so a failure left the Session
        // pointing at a conversation with no registry row; it now runs first.
        let prepared = if lifecycle_owned {
            Some(self.prepare_start_hooks(id, &workspace).await?)
        } else {
            None
        };
        let policy = self.store.db.request_recording_policy(&self.id);
        // SessionEnd can wait on a hook while another frontend changes the target.
        // Validate a separate populated handle before changing any live reference.
        self.end_hooks("other").await;
        let admission = async {
            let guard = shard.hold_incarnation()?;
            let (_, admitted_workspace) = shard.code_selection()
                .map_err(|error| crate::session_trust::diagnose(&self.store.db, paths, id, error))?;
            let prepared = if lifecycle_owned && workspace != admitted_workspace {
                Some(self.prepare_start_hooks(id, &admitted_workspace).await?)
            } else {
                prepared
            };
            let state =
                crate::worker_binding::observe_row(paths, id, shard.observe_provider()?, candidate)
                    .await?;
            if mode != PermissionMode::PlanMode && !state.observation_only {
                deepseek_code_core::services::memory_files::initialize_startup_indexes(
                    &self.hook_service_context(), &shard,
                )?;
            }
            let target = self.prepare_resumed_binding(&shard, state)?;
            if deepseek_code_core::super_agent::role::load(&shard, id)?.is_router() {
                let (_, restored) = self
                    .permissions
                    .configure_router(shard.clone(), self.launch_tool_rules.clone())?;
                if let Some(restored) = restored {
                    self.permissions.set_mode(
                        if restored == PermissionMode::BypassPermissions && !self.bypass_available {
                            PermissionMode::AskPermissions
                        } else {
                            restored
                        },
                    );
                }
            } else {
                deepseek_code_core::services::session_permission_mode::set(
                    &shard,
                    id,
                    &self.permissions,
                    mode,
                )?;
            }
            Ok::<_, anyhow::Error>((target, guard, admitted_workspace, prepared))
        }.await;
        let (target, guard, workspace, prepared) = match admission {
            Ok(admitted) => admitted,
            Err(error) => {
                if lifecycle_owned && !self.is_missing_workspace() {
                    self.finish_committed_start_hooks("resume").await;
                }
                return Err(error.context("Resume did not apply; current session retained"));
            }
        };
        if self.id != id { self.reset_local_mcp().await?; }
        {
            let mut manager = self.providers.lock().await;
            manager.binding = (*target).clone();
            self.binding = target;
            self.has_saved_providers |= reload_catalog;
            if changing_provider || self.id != id { self.startup_provider = None; }
        }
        self.workspace = workspace;
        if let Some(monitor) = self.engine.resource_monitor() {
            monitor.update_workspace(self.workspace.clone());
        }
        self.auto_route = false;
        self.missing_workspace = None;
        self.real_providers = Some(self.binding_state().providers.clone());
        if let Some(policy) = policy {
            shard.set_recording_policy(policy);
        }
        self.store = SessionStore::new(Arc::new(shard.scoped_stores()));
        self.id = id.to_owned();
        drop(guard);
        self.waiting_for_continue
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.replace_coordination().await;
        if prepared == Some(true) {
            self.finish_committed_start_hooks("resume").await;
        }
        Ok(())
    }

    /// Open a saved conversation for inspection without touching its directory,
    /// hooks, permission mode or database.
    async fn resume_saved_missing(
        &mut self,
        paths: &RuntimePaths,
        id: &str,
        shard: deepseek_code_core::db::session_store::SessionDb,
        saved: deepseek_code_core::db::conversation_repo::ConversationRow,
        path: std::path::PathBuf,
        missing_path: std::path::PathBuf,
        reason: String,
    ) -> Result<()> {
        let provider_id = saved
            .provider
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.binding_state().provider_id.clone());
        let model = saved
            .model
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.binding_state().model.clone());
        // Keep the last genuine writable catalog before entering display mode.
        if !self.is_missing_workspace() && !self.binding_state().observation_only {
            self.real_providers = Some(self.binding_state().providers.clone());
        }
        let saved_selection =
            crate::interactive_config::select_saved(paths, &provider_id, &model, None);
        let providers = match saved_selection {
            Ok(selection) => {
                // The catalog read from configuration is genuinely writable.
                self.real_providers = Some(selection.providers.clone());
                selection.providers
            }
            Err(_) => self
                .real_providers
                .clone()
                .unwrap_or_else(|| self.binding_state().providers.clone()),
        };
        let state = crate::worker_binding::display_snapshot(providers, &provider_id, &model);
        // No SessionEnd runs against the missing folder. The lifecycle host
        // decision is retained for the next available resume.
        self.host_lifecycle_owned |= self.lifecycle_owned;
        let lifecycle_owned = self.host_lifecycle_owned;
        self.end_hooks("other").await;
        let admission = async {
            let guard = shard.hold_incarnation()?;
            let (_, admitted) = shard
                .code_selection_for_inspection()
                .map_err(|error| crate::session_trust::diagnose(&self.store.db, paths, id, error))?;
            if matches!(
                admitted,
                deepseek_code_core::db::session_store::ResumedWorkspace::Available(_)
            ) {
                anyhow::bail!("The saved directory is available again; retry /resume");
            }
            let target =
                deepseek_code_core::native_engine::session_binding::SessionBinding::default();
            target.track_session(shard.clone());
            target.install(state)?;
            Ok::<_, anyhow::Error>((target.initialized()?, guard))
        }
        .await;
        let (target, guard) = match admission {
            Ok(admitted) => admitted,
            Err(error) => {
                // The current conversation is still valid; restore hooks only
                // when its own workspace is usable.
                if lifecycle_owned && !self.is_missing_workspace() {
                    self.finish_committed_start_hooks("resume").await;
                }
                return Err(error.context("Resume did not apply; current session retained"));
            }
        };
        if self.id != id { self.reset_local_mcp().await?; }
        self.providers.lock().await.binding = (*target).clone();
        self.binding = target;
        self.workspace = path.clone();
        if let Some(monitor) = self.engine.resource_monitor() {
            monitor.update_workspace(self.paths.data_dir.clone());
        }
        self.missing_workspace = Some(MissingWorkspace {
            path,
            missing_path,
            reason,
        });
        self.auto_route = false;
        self.startup_provider = None;
        self.store = SessionStore::new(Arc::new(shard.scoped_stores()));
        self.id = id.to_owned();
        drop(guard);
        self.waiting_for_continue
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Close the previous incarnation, but never register the missing folder.
        // The launch context stays for the next writable resume.
        self.close_coordination().await;
        Ok(())
    }

    /// A separate engine on the same providers, for side requests such as
    /// naming the session's topic while a turn runs.
    pub fn side_engine(&self) -> NativeEngine {
        runtime::create_engine(
            &self.paths,
            self.store.db.clone(),
            self.providers.clone(),
            self.permissions.clone(),
            Arc::new(FileCache::new()),
        )
    }

    pub async fn branch_saved(&mut self, paths: &RuntimePaths, title: &str) -> Result<String> {
        self.ensure_writable_workspace("/branch")?;
        anyhow::ensure!(
            title.chars().count() <= 200,
            "Session titles must be at most 200 characters"
        );
        let id = self.store.fork(&self.id)?;
        crate::session_commands::copy_settings(&self.store.db, &self.id, &id)?;
        if !title.is_empty() {
            self.store.db.rename_session(&id,title)?;
        }
        self.resume_saved(paths, &id).await?;
        Ok(id)
    }

    pub(crate) fn is_missing_workspace(&self) -> bool {
        self.missing_workspace.is_some()
    }

    pub(crate) fn missing_workspace(&self) -> Option<&MissingWorkspace> {
        self.missing_workspace.as_ref()
    }

    /// The full read-only banner shown after opening or switching to a session
    /// whose saved directory no longer exists.
    pub(crate) fn missing_workspace_banner_notice(&self) -> Option<String> {
        let missing = self.missing_workspace()?;
        // Multi-folder projects keep their surviving primary as `path`; the
        // banner must name the folder that actually disappeared.
        let shown = if missing.missing_path == missing.path {
            &missing.path
        } else {
            &missing.missing_path
        };
        let plain_missing = missing.reason
            == format!(
                "Directory no longer exists: {}",
                missing.missing_path.display()
            );
        let mut notice = format!(
            "\u{273b} Read-only mode: directory no longer exists ({}).",
            terminal_safe(&shown.to_string_lossy())
        );
        if !plain_missing {
            notice.push_str(&format!("\n  {}", terminal_safe(&missing.reason)));
        }
        notice.push_str("\n  History is available to inspect (Ctrl+O, /history, /export, /copy). Sending prompts and running tools are disabled; use /resume to switch sessions or restore the directory to continue.");
        Some(notice)
    }

    pub(crate) fn missing_workspace_notice(&self, action: &str) -> String {
        match self.missing_workspace() {
            Some(missing) => format!(
                "This session is in read-only mode because {} no longer exists; {action} was not submitted. Inspect history with Ctrl+O, /history, /export, or /copy, or switch sessions with /resume.",
                terminal_safe(&missing.missing_path.to_string_lossy())
            ),
            None => format!("This session is read-only; {action} was not submitted."),
        }
    }

    /// Defense in depth for every execution or mutation entry point.
    pub(crate) fn ensure_writable_workspace(&self, action: &str) -> Result<()> {
        if self.is_missing_workspace() {
            anyhow::bail!("{}", self.missing_workspace_notice(action));
        }
        Ok(())
    }

    pub fn permission_mode(&self) -> &'static str {
        if self.is_missing_workspace() {
            return "read-only";
        }
        match self.permissions.get_mode() {
            PermissionMode::AskPermissions => "ask",
            PermissionMode::AcceptEdits => "accept-edits",
            PermissionMode::PlanMode => "plan",
            PermissionMode::BypassPermissions => "bypass",
            PermissionMode::DontAsk => "dont-ask",
            PermissionMode::Auto => "auto",
        }
    }

    /// As in the reference CLI: ask, accept edits, plan, bypass (when the
    /// launch allows it), auto, then ask again.
    pub fn next_permission_mode(&self) -> &'static str {
        next_mode(self.permission_mode(), self.bypass_available)
    }

    pub async fn cycle_permission_mode(&self) -> Result<&'static str> {
        self.ensure_writable_workspace("permission mode changes")?;
        // Auto mode needs its classifier; without one the cycle goes on to ask.
        if self
            .set_permission_mode(self.next_permission_mode())
            .await
            .is_err()
        {
            self.set_permission_mode("ask").await?;
        }
        Ok(self.permission_mode())
    }

    pub(crate) async fn check_host_shell_permission(
        &self,
        input: &Value,
        user_prompt: &str,
        interactive: bool,
        hooks: &deepseek_code_core::services::tool_hooks::HookRunner,
        tool_use_id: &str,
    ) -> Result<deepseek_code_core::permissions::PermissionResult> {
        let context = crate::services::context(&self.paths)?;
        let provider = self.selected_provider().await?;
        let mut history = self
            .store
            .model_history(&self.id, &provider.provider.api_format)?;
        history.push(json!({"role":"user","content":user_prompt}));
        let tool = deepseek_code_core::permissions::PermissionContext {
            mcp_read_only: false,
            tool_name: "Bash".into(),
            tool_input: input.clone(),
            conversation_id: self.id.clone(),
            user_id: None,
            workspace_path: Some(self.workspace.to_string_lossy().into_owned()),
        };
        let authorization = deepseek_code_core::native_engine::auto_permissions::authorize(
            &context,
            &self.permissions,
            &tool,
            &provider,
            &history,
            interactive,
        )
        .await
        .with_denial_hook(Some(hooks), &tool, tool_use_id)
        .await;
        Ok(authorization.result)
    }

    /// Whether an approval can offer "switch to auto mode": only once auto
    /// permissions are configured, never as a way to enable them.
    pub async fn auto_mode_available(&self) -> bool {
        if self.permissions.get_mode() == PermissionMode::Auto {
            return false;
        }
        let Ok(context) = crate::services::context(&self.paths) else {
            return false;
        };
        match self.selected_provider().await {
            Ok(provider) => {
                deepseek_code_core::native_engine::auto_permissions::configured(&context, &provider)
                    .is_ok()
            }
            Err(_) => false,
        }
    }

    /// Prepare configuration without saving it before the user selects Auto.
    pub(crate) async fn approval_auto_config(
        &self,
    ) -> Result<deepseek_code_core::permissions::auto_config::AutoConfig> {
        use deepseek_code_core::permissions::auto_config::{self, ClassifierSelection};
        let context = crate::services::context(&self.paths)?;
        let mut config = auto_config::load(&context)?;
        // A first-time menu setup must retain a human fallback through the host.
        // Preserve an existing configuration, including an explicit deny policy.
        if context.db.global().setting::<serde_json::Value>(deepseek_code_core::db::session_store::GlobalSetting::MachinePreference(auto_config::KEY))?
            .is_none()
        {
            config.failure_policy = auto_config::FailurePolicy::Manual;
        }
        config.enabled = true;
        config
            .classifier
            .get_or_insert(ClassifierSelection::Current);
        // Auto remains usable without a classifier: unknown tools then fall
        // back to manual approval. Validation happens when the classifier is
        // actually requested, not when the mode is selected.
        Ok(config)
    }

    pub(crate) async fn approval_auto_available(&self) -> bool {
        self.permissions.get_mode() != PermissionMode::Auto
            && self.approval_auto_config().await.is_ok()
    }

    pub async fn set_permission_mode(&self, value: &str) -> Result<()> {
        self.ensure_writable_workspace("permission mode changes")?;
        if deepseek_code_core::services::background_sessions::worker_directory(
            &self.paths.data_dir,
            &self.id,
        )?
        .is_none()
        {
            if let Some(job) =
                deepseek_code_core::services::background_sessions::executing_in_session(&self.paths.data_dir, &self.selected_session()?)?
                    .into_iter()
                    .find(|job| {
                        job.session_id == self.id
                            && matches!(
                                job.status.as_str(),
                                "starting" | "running" | "unresponsive"
                            )
                    })
            {
                anyhow::bail!("This session has active background work; use /tasks attach {} to change its permission mode", job.id);
            }
        }
        let mode = deepseek_code_core::services::session_permission_mode::parse(value)?;
        if mode == PermissionMode::Auto {
            if let Err(error) = deepseek_code_core::native_engine::auto_permissions::configured(
                &crate::services::context(&self.paths)?,
                &self.selected_provider().await?,
            ) {
                eprintln!(
                    "Auto classifier is unavailable ({error:#}); unknown tools will require manual approval."
                );
            }
        }
        anyhow::ensure!(mode != PermissionMode::BypassPermissions || self.bypass_available, "Bypass permissions mode needs a launch with --dangerously-skip-permissions or --allow-dangerously-skip-permissions");
        deepseek_code_core::services::session_permission_mode::set(
            &self.store.db,
            &self.id,
            &self.permissions,
            mode,
        )?;
        deepseek_code_core::permissions::set_full_access(
            self.full_access && mode == PermissionMode::BypassPermissions,
        );
        Ok(())
    }

    pub(crate) fn activate_router_policy(&self) -> Result<()> {
        let router = self.selected_session()?;
        let lease = Arc::new(router.acquire_execution()?);
        self.permissions
            .configure_router(router.clone(), self.launch_tool_rules.clone())?;
        self.publish_router_permissions(&router, &lease)
    }

    fn publish_router_permissions(
        &self,
        router: &deepseek_code_core::db::session_store::SessionDb,
        lease: &Arc<deepseek_code_core::services::session_messages::ExecutionLease>,
    ) -> Result<()> {
        self.permissions
            .own_router_policy_with(router, lease, |flags| {
                deepseek_code_core::services::permission_updates::load_settings(
                    &self.paths.data_dir,
                    &self.workspace,
                    true,
                )?
                .apply(&self.permissions, &self.id, flags)?;
                self.permissions
                    .set_session_rules(&self.id, crate::permission_commands::load(self)?);
                Ok(())
            })
    }

    fn apply_settings_permissions(&self, cli: &Cli) -> Result<()> {
        if self.permissions.has_router_policy(&self.id) {
            return Ok(());
        }
        let loaded = deepseek_code_core::services::permission_updates::load_settings(
            &self.paths.data_dir,
            &self.workspace,
            true,
        )?;
        loaded.apply(
            &self.permissions,
            &self.id,
            crate::launch_permissions::rules(cli)?,
        )
    }

    pub async fn close(&self) -> Result<()> {
        if let Err(error) = self.store.db.release_binding_requester(&self.binding_requester) {
            eprintln!("Could not release binding notice: {error:#}");
        }
        deepseek_code_core::services::async_hooks::cancel_shared(&self.paths.data_dir, &self.id)
            .await;
        self.close_local_resources().await
    }

    /// Close only this process's resources. A read-only observer must not write
    /// a shared cancel signal for hooks owned by the other worker, so only the
    /// in-process task registry is cancelled here.
    pub async fn close_local(&self) -> Result<()> {
        if let Err(error) = self.store.db.release_binding_requester(&self.binding_requester) {
            eprintln!("Could not release binding notice: {error:#}");
        }
        deepseek_code_core::services::async_hooks::cancel(&self.id).await;
        self.close_local_resources().await
    }

    async fn close_local_resources(&self) -> Result<()> {
        self.engine.cancel_turn(&self.id).await;
        self.ide.disconnect().await;
        deepseek_code_core::tools::shutdown_lsp_servers().await;
        let _guard = self.mcp_gate.lock().await;
        if let Some(manager) = &self.mcp { manager.shutdown_all().await?; }
        Ok(())
    }

    /// Close this session's registry incarnation, if any.
    ///
    /// Best effort by design: peer visibility must never turn teardown into a
    /// failure, and a killed process is reported as `Gone` by owner proof.
    pub(crate) async fn close_coordination(&mut self) {
        if let Some(mut guard) = self.coordination.take() {
            let _ = guard.close().await;
        }
    }

    /// Shut the session down and always await registry closure afterwards.
    ///
    /// The shutdown result is preserved, so a caller that reports it still sees
    /// the original error even though the incarnation was released.
    pub(crate) async fn close_owned(&mut self) -> Result<()> {
        let shutdown = self.close().await;
        self.close_coordination().await;
        shutdown
    }

    /// Close this terminal without cancelling another worker's shared hooks.
    pub(crate) async fn close_owned_local(&mut self) -> Result<()> {
        let shutdown = self.close_local().await;
        self.close_coordination().await;
        shutdown
    }

    /// Publish the launch's registry incarnation now that startup succeeded.
    pub(crate) async fn activate_coordination(
        &mut self,
        prepared: crate::local_coordination::PreparedCoordination,
    ) {
        if self.coordination_mode != crate::local_coordination::RegistrationMode::Automatic {
            return;
        }
        if self.is_missing_workspace() {
            // Keep the launch decision, but publish no incarnation for a
            // directory that cannot be the session's working root.
            self.coordination_context = Some(prepared.context);
            self.coordination = None;
            return;
        }
        self.publish_coordination(&prepared).await;
    }

    /// Publish one prepared decision and keep it for the next incarnation.
    async fn publish_coordination(
        &mut self,
        prepared: &crate::local_coordination::PreparedCoordination,
    ) {
        self.coordination_context = Some(prepared.context.clone());
        self.coordination = if prepared.enabled && !self.is_missing_workspace() {
            crate::local_coordination::register_with_context(
                &prepared.context,
                self.paths.data_dir.clone(),
                self.id.clone(),
                self.workspace.clone(),
            )
            .await
        } else {
            None
        };
    }

    /// The native launch root a child of this session must inherit.
    pub(crate) fn coordination_child_root(&self) -> Option<&std::ffi::OsStr> {
        self.coordination_context
            .as_ref()
            .and_then(|context| context.child_root())
    }

    /// Replace the incarnation after a committed transition.
    ///
    /// The opt-in decision is read again once. A disabled edit therefore closes
    /// the old row and publishes nothing, while the launch context is retained
    /// so a later re-enable never re-resolves the root. An unchanged session
    /// keeps its guard: this only runs from a committed resume, clear or switch.
    async fn replace_coordination(&mut self) {
        if self.coordination_mode != crate::local_coordination::RegistrationMode::Automatic {
            return;
        }
        let Some(context) = self.coordination_context.clone() else {
            return;
        };
        if self.is_missing_workspace() {
            if let Some(mut previous) = self.coordination.take() {
                let _ = previous.close().await;
            }
            return;
        }
        let prepared = crate::local_coordination::prepare_next_incarnation(
            context,
            self.paths.data_dir.clone(),
        )
        .await;
        let previous = self.coordination.take();
        self.publish_coordination(&prepared).await;
        // Closed even when the new attempt is disabled or failed.
        if let Some(mut previous) = previous {
            let _ = previous.close().await;
        }
    }

    /// Follows EnterWorktree/ExitWorktree from the last turn: the bound
    /// worktree, or the recorded source folder once a worktree is left.
    pub fn sync_workspace(&mut self) -> Result<()> {
        if self.is_missing_workspace() {
            return Ok(());
        }
        let target = match deepseek_code_core::worktree::hooks::status(&self.store.db, &self.id)? {
            Some(state) => state["path"].as_str().map(std::path::PathBuf::from),
            // A worktree checkout has a .git file; the main checkout a directory.
            None if self.workspace.join(".git").is_file() => self.store.db.conversation_metadata(&self.id)?.and_then(|row|row.workspace_path.map(Into::into)),
            None => None,
        };
        if let Some(target) = target.filter(|path| path.is_dir() && *path != self.workspace) {
            std::env::set_current_dir(&target)?;
            self.workspace = target;
            if let Some(monitor) = self.engine.resource_monitor() {
                monitor.update_workspace(self.workspace.clone());
            }
            // Only an actual change asks the registry worker for a new
            // observation; the fenced write stays on that worker.
            if let Some(guard) = self.coordination.as_ref() {
                guard.request_workspace_refresh(self.workspace.clone());
            }
        }
        Ok(())
    }

    pub(crate) fn waiting_for_continue(&self) -> bool {
        self.waiting_for_continue
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn configure_turn_host(&self, terminal_input: bool) -> Result<()> {
        let approval_available = terminal_input
            || (self.sdk_permissions.is_some() && !self.sdk_overrides.disable_tool_approval)
            || std::env::var_os(deepseek_code_core::services::background_sessions::CONTROL_ENV)
                .is_some();
        self.engine.set_auto_manual_interactive(approval_available);
        self.engine
            .set_permission_host_available(approval_available);
        self.engine.set_local_goal_frontend(
            deepseek_code_core::services::background_sessions::worker_directory(
                &self.paths.data_dir,
                &self.id,
            )?
            .is_some(),
        );
        self.permissions
            .set_session_rules(&self.id, crate::permission_commands::load(self)?);
        Ok(())
    }

    pub(crate) fn admitted_request_launch(&self) -> RequestLaunch {
        let mut launch = self
            .request_launch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !self.admits_launch_options() {
            launch.effort = None;
            launch.max_tokens = None;
        }
        launch
    }

    /// Build the request in the owning frontend. The caller supplies its rows.
    pub(crate) async fn request_template(&self, launch: RequestLaunch) -> Result<ChatRequest> {
        let mut system = match &self.sdk_overrides.system_prompt {
            Some(prompt) => prompt.clone(),
            None => launch.system,
        };
        let response_schema = match &self.sdk_overrides.response_schema {
            Some(schema) => Some(schema.clone()),
            None => launch.schema,
        };
        let hook_context = deepseek_code_core::services::session_hooks::context(
            &self.hook_service_context(),
            &self.id,
        )?;
        if !hook_context.is_empty() {
            system.push_str("\nSessionStart hook context:\n");
            system.push_str(&hook_context);
            system.push('\n');
        }
        system.push_str(&crate::display_commands::style_prompt(self)?);
        system.push_str(&crate::ide_commands::selection_prompt(self).await?);
        if let Some(goal) = crate::session_commands::goal_prompt(self)? {
            system.push_str(&goal);
        }
        if let Some(extra) = self.session_system_prompt()? {
            system.push_str(&extra);
        }
        Ok(ChatRequest {
            conversation_id: self.id.clone(),
            context_boundary: None,
            assistant_message_id: None,
            messages: Vec::new(),
            model: self.binding_state().model.clone(),
            provider_id: if self.auto_route {
                None
            } else {
                Some(self.binding_state().provider_id.clone())
            },
            effort: crate::session_commands::effective_effort(self, launch.effort.as_deref())?,
            system_prompt: Some(system),
            standalone_frontend: true,
            max_tokens: launch.max_tokens,
            max_turns: None,
            response_schema,
            workspace_path: Some(self.workspace.to_string_lossy().into_owned()),
            temperature: None,
            top_p: None,
            reasoning_mode: None,
            session_origin: Some(deepseek_code_core::prompt::SessionOrigin {
                surface: "cli".to_string(),
                sender_id: std::env::var("USER")
                    .or_else(|_| std::env::var("USERNAME"))
                    .ok()
                    .filter(|s| !s.trim().is_empty()),
                ..Default::default()
            }),
        })
    }

    pub(crate) async fn prepare_request_host(&self, terminal_input: bool) -> Result<bool> {
        self.configure_turn_host(terminal_input)?;
        let local_terminal = self.local_terminal_owns_turn(terminal_input)?;
        let context_usage = if local_terminal {
            match (
                self.context_window().await.filter(|window| *window > 0),
                crate::session_commands::active_history(self),
            ) {
                (Some(window), Ok((_, used))) => Some((used as u64, window as u64)),
                _ => None,
            }
        } else {
            None
        };
        self.engine.set_context_usage(context_usage);
        Ok(local_terminal)
    }

    /// Whether a local terminal owns this turn: it either passed its input
    /// reader, or the turn runs in the session worker of a live terminal, whose
    /// control directory proves ownership. The worker case has no `input`.
    fn local_terminal_owns_turn(&self, terminal_input: bool) -> Result<bool> {
        Ok(self.sdk_permissions.is_none()
            && (terminal_input
                || deepseek_code_core::services::background_sessions::worker_directory(
                    &self.paths.data_dir,
                    &self.id,
                )?
                .is_some()))
    }

    pub(crate) fn allow_automatic_wake(&self) {
        self.waiting_for_continue
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// A user-submitted prompt starts a fresh `--max-turns` budget. Notification
    /// wake-ups keep counting against the run that produced the managed work.
    fn begin_run_requests(&self) {
        self.run_model_requests
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn run_requests(&self) -> u64 {
        self.run_model_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn record_run_requests(&self, requests: u64) {
        self.run_model_requests
            .fetch_add(requests, std::sync::atomic::Ordering::Relaxed);
    }

    /// One-shot JSON output: hold the turn's document while managed background
    /// work can still start another turn.
    pub(crate) fn defer_json_result(&self, defer: bool) {
        self.defer_json_result
            .store(defer, std::sync::atomic::Ordering::Relaxed);
    }

    fn defers_json_result(&self) -> bool {
        self.defer_json_result
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Writes the single result a deferred one-shot JSON run kept back.
    pub(crate) fn flush_pending_json_result(&self) -> Result<()> {
        let pending = self.pending_json_result.lock().unwrap().take();
        if let Some(payload) = pending {
            emit_json(&payload)?;
        }
        Ok(())
    }

    /// Keeps idle notifications and remote prompts from starting a turn until
    /// the user submits explicit input. Used while another process owns the
    /// session, so observation never auto-submits queued work.
    pub(crate) fn hold_automatic_wake(&self) {
        self.waiting_for_continue
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) async fn turn(
        &self,
        cli: &Cli,
        prompt: &str,
        input: &mut Option<TerminalInput>,
        mut origin: TurnOrigin<'_>,
    ) -> Result<()> {
        self.ensure_writable_workspace("the prompt")?;
        // Verify session credentials before opening a turn timer or persisting
        // the user prompt into session.db so a rejected launch leaves no orphan
        // user row behind.
        if !self.auto_route {
            self.selected_provider().await?.ensure_current()?;
        }
        // A new user prompt owns a new `--max-turns` budget; queued notification
        // turns run from `dispatch_input` and keep counting against this run.
        self.begin_run_requests();
        self.apply_settings_permissions(cli)?;
        // Idle callers must check the resume gate before submitting a turn.
        self.allow_automatic_wake();
        // Attach @-mentioned files once, in the frontend; a worker receives the
        // expanded prompt and must not attach them again.
        let frontend =
            std::env::var_os(deepseek_code_core::services::background_sessions::CONTROL_ENV)
                .is_none();
        let mentioned = (frontend && self.sdk_content.is_none())
            .then(|| crate::mentions::expand(&self.workspace, prompt))
            .flatten();
        let prompt = mentioned.as_deref().unwrap_or(prompt);
        if frontend {
            crate::extended_commands::record_branch(self);
        }
        // Frontends record original human input before skill expansion/worker handoff.
        // A worker receives synthesized context and must never re-label it as user intent.
        if let (true, TurnOrigin::User(raw)) = (frontend, origin) {
            // A prompt from the command line was not typed at the prompt.
            if input.is_some() && !crate::terminal::sent_lines().iter().any(|line| line == raw) {
                crate::terminal::remember_line(raw);
            }
            deepseek_code_core::services::permission_authority::record_user(
                &self.store.db,
                &self.id,
                self.sdk_content.as_ref().unwrap_or(&json!(raw)),
            )?;
        }
        // Keep engine/goal futures out of the outer host stack. Debug builds on
        // Windows otherwise exhaust the process stack before a worker can run.
        if self.sdk_content.is_some() {
            return Box::pin(self.run_turn_origin(cli, prompt, input, origin, true)).await;
        }
        let hook_session = self.id.clone();
        let hook_interactive = input.is_some() && cli.output_format == OutputFormat::Text;
        let prepared = if matches!(origin, TurnOrigin::Alias(_)) {
            crate::skill_commands::PreparedInvocation::NotHandled
        } else {
            tokio::select! {
                prepared = crate::hook_progress::during(&hook_session, hook_interactive, crate::skill_commands::prepare_invocation(cli, self, prompt, input)) => prepared?,
                _ = crate::signals::interrupted() => bail!("Skill invocation cancelled"),
            }
        };
        let expanded;
        let prompt = match prepared {
            crate::skill_commands::PreparedInvocation::NotHandled => prompt,
            crate::skill_commands::PreparedInvocation::Inline(value) => {
                expanded = value;
                expanded.as_str()
            }
            crate::skill_commands::PreparedInvocation::Background(job) => {
                return crate::skill_commands::finish_background(cli, self, job, input).await;
            }
        };
        crate::session_commands::migrate_goal(self)?;
        deepseek_code_core::services::session_goals::begin_input(&self.store.db, &self.id)?;
        if self.uses_worker() {
            return crate::worker_frontend::turn(cli, self, prompt, input, origin, None).await;
        }
        let mut next = prompt.to_owned();
        loop {
            let goal =
                deepseek_code_core::services::session_goals::active(&self.store.db, &self.id)?;
            if let (Some(goal), Some(limit)) = (&goal, cli.max_turns) {
                if goal.model_requests.saturating_sub(goal.run_start_requests) >= u64::from(limit) {
                    deepseek_code_core::services::session_goals::pause(
                        &self.store.db,
                        &self.id,
                        &goal.id,
                        "Maximum turns reached",
                    )?;
                    crate::session_commands::goal_notice(
                        "Goal paused: maximum turns reached. Send a message to continue.",
                    );
                    break;
                }
            }
            let result = async {
                Box::pin(self.run_turn_origin(cli, &next, input, origin, true)).await?;
                if (input.is_none() || cli.output_format != OutputFormat::Text)
                    && std::env::var_os(
                        deepseek_code_core::services::background_sessions::CONTROL_ENV,
                    )
                    .is_none()
                {
                    return Ok::<Option<String>, anyhow::Error>(None);
                }
                if let Some(kickoff) = deepseek_code_core::services::goal_proposals::activate(
                    &self.store.db,
                    &self.id,
                    &self.paths.data_dir,
                    &self.workspace,
                    &self.permissions,
                )? {
                    crate::session_commands::goal_notice("Approved session goal is now active.");
                    return Ok::<Option<String>, anyhow::Error>(Some(kickoff));
                }
                Box::pin(crate::session_commands::goal_check(self)).await
            }
            .await;
            match result {
                Ok(Some(followup)) => {
                    next = followup;
                    origin = TurnOrigin::GoalContinuation;
                }
                Ok(None) => break,
                Err(error) => {
                    let discarded = deepseek_code_core::services::goal_proposals::discard(
                        &self.store.db,
                        &self.id,
                    );
                    if error.is::<crate::terminal_output::StdoutWriteFailed>() {
                        if let Some(goal) = goal {
                            let _ = deepseek_code_core::services::session_goals::pause(
                                &self.store.db,
                                &self.id,
                                &goal.id,
                                &error.to_string(),
                            );
                        }
                        return Err(error);
                    }
                    discarded?;
                    if let Some(goal) = goal {
                        if crate::session_commands::retryable_goal_error(
                            &error,
                            std::env::var_os(
                                deepseek_code_core::services::background_sessions::CONTROL_ENV,
                            )
                            .is_some(),
                        ) {
                            if let Some(retry) =
                                deepseek_code_core::services::session_goals::arm_retry(
                                    &self.store.db,
                                    &self.id,
                                    &goal.id,
                                    &error.to_string(),
                                )?
                            {
                                let seconds = (retry.retry_after_ms.unwrap_or_default()
                                    - chrono::Utc::now().timestamp_millis())
                                .max(0)
                                    / 1000;
                                crate::session_commands::goal_notice(&format!("Goal still active: transient connection failure. Retrying in {seconds}s ({}/3). Send a message to retry now, or /goal clear to stop.", retry.retry_attempts));
                                match crate::session_commands::wait_goal_retry(self, &goal.id).await
                                {
                                    Ok(true) => {
                                        origin = TurnOrigin::ErrorResume;
                                        next = format!("Resume unfinished work toward the explicitly authorized goal: {}. Review existing progress first and do not repeat completed operations. Stay within existing permissions.", goal.condition);
                                        continue;
                                    }
                                    Ok(false) => break,
                                    Err(cancelled) => {
                                        deepseek_code_core::services::session_goals::pause(
                                            &self.store.db,
                                            &self.id,
                                            &goal.id,
                                            &cancelled.to_string(),
                                        )?;
                                        return Err(cancelled);
                                    }
                                }
                            }
                        }
                        if deepseek_code_core::services::session_goals::pause(
                            &self.store.db,
                            &self.id,
                            &goal.id,
                            &error.to_string(),
                        )? {
                            crate::session_commands::goal_notice("Goal paused. Send a message to continue, or /goal clear to remove it.");
                        }
                    }
                    // A background worker hands its supervisor a sanitized
                    // failure so task state can explain the exit. The summary is
                    // built from the typed error, never from stdout/stderr.
                    if let Some(directory) = std::env::var_os(
                        deepseek_code_core::services::background_sessions::CONTROL_ENV,
                    ) {
                        let _ = deepseek_code_core::services::background_sessions::record_worker_failure(
                            std::path::Path::new(&directory),
                            &error,
                        );
                    }
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub async fn wake_hooks(&self, cli: &Cli, input: &mut Option<TerminalInput>) -> Result<()> {
        self.ensure_writable_workspace("hook wakes")?;
        if self.uses_worker() {
            return crate::worker_frontend::turn(cli, self, "Async hook feedback", input, TurnOrigin::Generated, Some(crate::worker_frontend::WorkerInput::HookWake)).await;
        }
        Box::pin(self.run_turn_origin(cli, "", input, TurnOrigin::HookWake, true)).await
    }

    #[cfg(test)]
    async fn run_turn(
        &self,
        cli: &Cli,
        prompt: &str,
        input: &mut Option<TerminalInput>,
        origin: TurnOrigin<'_>,
    ) -> Result<()> {
        self.run_turn_origin(cli, prompt, input, origin, true).await
    }

    pub(crate) async fn turn_initial_hook(
        &self,
        cli: &Cli,
        prompt: &str,
        input: &mut Option<TerminalInput>,
        publish: bool,
    ) -> Result<()> {
        self.ensure_writable_workspace("the initial hook turn")?;
        self.apply_settings_permissions(cli)?;
        if self.uses_worker() {
            return crate::worker_frontend::turn(cli, self, prompt, input, TurnOrigin::Generated, Some(crate::worker_frontend::WorkerInput::InitialHook { publish })).await;
        }
        self.run_turn_origin(cli, prompt, input, TurnOrigin::InitialHook, publish)
            .await
    }

    pub(crate) async fn sdk_cancelled(&self) {
        if let Some(mut interrupt) = self.sdk_interrupt.clone() {
            loop {
                if *interrupt.borrow_and_update() {
                    return;
                }
                if interrupt.changed().await.is_err() {
                    break;
                }
            }
        }
        std::future::pending::<()>().await;
    }

    async fn sdk_cancellable<T>(
        &self,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.sdk_cancelled() => bail!("Interrupted by SDK host"),
            result = future => result,
        }
    }

    pub(crate) async fn dispatch_input(&self,cli:&Cli,item:deepseek_code_core::services::input_queue::QueueItem,input:&mut Option<TerminalInput>)->Result<()> {
        self.apply_settings_permissions(cli)?;
        // Defensive re-check: the caller normally waits for an idle session,
        // but a race with another owner must not disappear into a raw lock
        // error or consume the queued item.
        if let Some(occupancy) = crate::worker_frontend::occupancy(self)? {
            anyhow::bail!(
                "{} The queued input was not submitted.",
                crate::worker_frontend::occupancy_message(self, &occupancy)
            );
        }
        if self.uses_worker() {
            let (prompt, _) = deepseek_code_core::db::message_repo::prepare_user_message(&item.content)?;
            return crate::worker_frontend::turn(cli, self, &prompt, input, TurnOrigin::Generated, Some(crate::worker_frontend::WorkerInput::Queued { request_id: item.request_id, revision: item.revision })).await;
        }
        self.execute_queued(cli, item, input).await
    }

    pub(crate) async fn execute_queued(&self, cli: &Cli, item: deepseek_code_core::services::input_queue::QueueItem, input: &mut Option<TerminalInput>) -> Result<()> {
        let (prompt, _) =
            deepseek_code_core::db::message_repo::prepare_user_message(&item.content)?;
        let origin = TurnOrigin::Queue(&item.prompt_origin, &item.content);
        let mut completion = TurnCompletion {
            queued: Some(&item),
            ..Default::default()
        };
        let result = self
            .run_and_finalize_turn(cli, &prompt, input, origin, true, &mut completion)
            .await;
        match completion.stdout_failure {
            Some(failure) => Err(failure.into()),
            None => result,
        }
    }

    async fn run_turn_origin(
        &self,
        cli: &Cli,
        prompt: &str,
        input: &mut Option<TerminalInput>,
        origin: TurnOrigin<'_>,
        publish: bool,
    ) -> Result<()> {
        let mut completion = TurnCompletion::default();
        let result = self
            .run_and_finalize_turn(cli, prompt, input, origin, publish, &mut completion)
            .await;
        match completion.stdout_failure {
            Some(failure) => Err(failure.into()),
            None => result,
        }
    }

    async fn run_and_finalize_turn(
        &self,
        cli: &Cli,
        prompt: &str,
        input: &mut Option<TerminalInput>,
        origin: TurnOrigin<'_>,
        publish: bool,
        completion: &mut TurnCompletion<'_>,
    ) -> Result<()> {
        self.ensure_writable_workspace("the prompt")?;
        // Verify session credentials before opening a turn timer or persisting
        // the user prompt into session.db so a rejected launch leaves no orphan
        // user row behind.
        if !self.auto_route {
            self.selected_provider().await?.ensure_current()?;
        }
        // Own the session before the turn becomes visible, and keep that
        // ownership until the turn is persisted. The engine only borrows a clone
        // while it runs, so a terminal that resumes during compaction, hooks or
        // finalization cannot mistake the turn for an abandoned one.
        //
        // This is exclusive admission: a second top-level turn - from another
        // Session object, another thread or another process - is rejected here,
        // before any turn record, queued input or model request.
        let turn_lease = match self.store.db.executor_history(&self.id)?.execution_lease() {
            Ok(lease) => lease.map(std::sync::Arc::new),
            Err(error) => {
                // The raw OS lock error is diagnostic only. Report the owner in
                // the same actionable terms the REPL uses for an occupied
                // session, and never echo `lock acquisition failed` to the user.
                tracing::warn!("Session execution lease not acquired for {}: {error:#}", self.id);
                let message = match crate::worker_frontend::occupancy(self) {
                    Ok(Some(occupancy)) => {
                        crate::worker_frontend::occupancy_message(self, &occupancy)
                    }
                    _ => "A turn is still running in another process; observe it or wait for it to finish.".to_string(),
                };
                return Err(anyhow::anyhow!(
                    "{message} The current prompt was not submitted."
                ));
            }
        };
        if let Some(lease) = &turn_lease {
            if self.permissions.has_router_policy(&self.id) {
                let shard = self.selected_session()?;
                self.publish_router_permissions(&shard, lease)?;
            }
        }
        {
            let _mcp_init = self.mcp_gate.lock().await;
            self.ensure_mcp().await?;
        }
        let mut turn = match &completion.queued {
            Some(item) => self.store.db.start_desktop_input(&self.id,turn_lease.clone().context("Missing queue execution lease")?,item)?,
            None=>self.store.db.start_turn_timer(&self.id)?,
        };
        deepseek_code_core::services::background_sessions::bind_report_turn(
            &self.paths.data_dir,
            &self.id,
            &turn.record().turn_id,
        )?;
        let compaction_gate = Default::default();
        let sdk_usage_format = self
            .binding
            .resolve(None)
            .map(|provider| provider.sdk_usage_format());
        let mut recovery_requests = Vec::new();
        let mut result = async {
            let first = self.run_timed_turn(cli, prompt, input, origin, publish, &mut turn, completion, turn_lease.clone(), &compaction_gate).await;
            match first {
                Err(error) if completion.stdout_failure.is_none() && !matches!(origin, TurnOrigin::HookWake | TurnOrigin::InitialHook) && deepseek_code_core::performance::is_context_overflow(&error) => {
                    recovery_requests.extend(completion.requests.iter().cloned());
                    if let Err(log_error) = crate::request_attempts::record(&self.paths.data_dir, &self.id, &json!({
                        "type":"request_turn_attempt_end", "turnId":turn.record().turn_id,
                        "outcome":"failed", "failure":completion.failure, "diagnostic":error.to_string(),
                        "timestampMs":chrono::Utc::now().timestamp_millis(),
                    })) {
                        crate::compaction::notice(&format!("Could not save request attempt log: {log_error}"));
                    }
                    // Recovery errors must reach the same finalization as requests.
                    let local_estimate = format!("{error:#}").contains("exceeds the configured context window");
                    match crate::session_commands::reactive_compact(self, completion.admitted_message.as_deref(), &mut turn, &compaction_gate, cli.output_format, local_estimate).await {
                        Ok(None) => {
                            recovery_requests.clear();
                            Err(error)
                        }
                        Err(recovery_error) => {
                            completion.failure = Some(json!({"stage":"compaction", "cause":format!("{recovery_error:#}")}));
                            if let Some(payload) = completion.sdk_result.as_mut() {
                                payload["stop_reason"] = if is_turn_cancel_error(&recovery_error) { json!("cancelled") } else { Value::Null };
                                payload["structured_output"] = Value::Null;
                            }
                            Err(recovery_error)
                        }
                        Ok(Some(admitted)) => {
                            let previous = completion.sdk_result.take();
                            *completion = TurnCompletion { admitted_message: Some(admitted), queued: completion.queued.take(), ..Default::default() };
                            // Retrying after compaction stays inside this turn and
                            // keeps its ownership; a failure here would mean the
                            // lease was lost, so it must not be ignored.
                            let result = self.run_timed_turn(cli, prompt, input, origin, publish, &mut turn, completion, turn_lease.clone(), &compaction_gate).await;
                            completion.sdk_result = Some(merge_attempt_results(previous, completion.sdk_result.take()));
                            result
                        }
                    }
                }
                result => result,
            }
        }.await;
        if self
            .sdk_interrupt
            .as_ref()
            .is_some_and(|interrupt| *interrupt.borrow())
        {
            result = Err(anyhow::anyhow!("Interrupted by SDK host"));
        }
        let status = match &result {
            Err(error) if is_turn_cancel_error(error) => {
                deepseek_code_core::db::turn_repo::TurnStatus::Cancelled
            }
            Err(_) => deepseek_code_core::db::turn_repo::TurnStatus::Failed,
            Ok(_) => completion
                .status
                .unwrap_or(deepseek_code_core::db::turn_repo::TurnStatus::Failed),
        };
        if !recovery_requests.is_empty() {
            recovery_requests.extend(completion.requests.iter().cloned());
            let segment = turn.ensure_segment()?;
            turn.history().save_segment(&segment,SegmentUpdate {
                snapshots: Some(&json!(recovery_requests)), ..Default::default()
            })?;
        }
        let record = turn.finish(status)?;
        drop(turn_lease);
        let terminal_event = json!({"type":"request_turn_end", "turnId":record.turn_id,
            "outcome":status, "failure":completion.failure,
            "timestampMs":chrono::Utc::now().timestamp_millis()});
        if let Err(error) =
            crate::request_attempts::record(&self.paths.data_dir, &self.id, &terminal_event)
        {
            crate::compaction::notice(&format!("Could not save request outcome: {error}"));
        }
        if cli.output_format == OutputFormat::StreamJson {
            emit_json(
                &json!({"type":"turn_timing","turn":record,"assistant_id":turn.message_id()}),
            )?;
        }
        if cli.output_format != OutputFormat::Text && (publish || result.is_err()) {
            let error = result.as_ref().err().map(|error| format!("{error:#}"));
            let cost = deepseek_code_core::services::usage::session_cost(
                &self.store.db,
                &self.id,
                &self.paths.read_config()?,
            )
            .map(|cost| cost["known_subtotal_usd"].as_f64().unwrap_or(0.0))
            .unwrap_or(0.0);
            let mut payload = complete_sdk_result(completion.sdk_result.take(), cost);
            payload["usage"] = self
                .selected_session()?
                .repository()
                .turn_usage(&record.turn_id, sdk_usage_format)?;
            payload["session_id"] = json!(self.id);
            payload["subtype"] = json!(crate::sdk_messages::result_subtype(error.as_deref()));
            payload["is_error"] = json!(result.is_err());
            payload["error"] = json!(error);
            payload["duration_ms"] = json!(record.elapsed_ms.unwrap_or(0));
            payload["duration_api_ms"] = json!(record.elapsed_ms.unwrap_or(0));
            payload["turn"] = json!(record);
            if cli.output_format == OutputFormat::Json
                && result.is_ok()
                && self.defers_json_result()
            {
                // A completion notification may still wake another turn, even
                // when the task finished before this turn did. The wait loop
                // flushes the last held document once the run is final.
                *self.pending_json_result.lock().unwrap() = Some(payload);
            } else {
                *self.pending_json_result.lock().unwrap() = None;
                emit_json(&payload)?;
            }
        }
        if status == deepseek_code_core::db::turn_repo::TurnStatus::Completed {
            if let Some(pending) = completion.suggestion.take().and_then(|(capture, origin)| {
                let guard = Arc::new(origin.complete(turn.message_id()?).ok()??);
                Some(crate::prompt_suggestion::Pending { capture, guard })
            }) {
                if self.sdk_permissions.is_some()
                    || (input.is_none()
                        && self.coordination_mode
                            != crate::local_coordination::RegistrationMode::HostOwned)
                {
                    // SDK input and the one-shot worker own their follow-up lifetime.
                    *self.pending_suggestion.lock().unwrap() = Some(pending);
                } else {
                    tokio::spawn(deepseek_code_core::foreground::inherit(pending.generate()));
                }
            }
        }
        if cli.output_format != OutputFormat::Text {
            result.map_err(|error| {
                if error
                    .downcast_ref::<crate::output::ReportedError>()
                    .is_some()
                {
                    error
                } else {
                    crate::output::ReportedError(format!("{error:#}")).into()
                }
            })
        } else {
            result
        }
    }

    async fn run_timed_turn(
        &self,
        cli: &Cli,
        prompt: &str,
        input: &mut Option<TerminalInput>,
        origin: TurnOrigin<'_>,
        publish: bool,
        turn: &mut deepseek_code_core::db::turn_repo::TurnTimer,
        completion: &mut TurnCompletion<'_>,
        execution_lease: Option<
            std::sync::Arc<deepseek_code_core::services::session_messages::ExecutionLease>,
        >,
        compaction_gate: &deepseek_code_core::services::compaction::AutoCompactionGate,
    ) -> Result<()> {
        let hook_wake = origin == TurnOrigin::HookWake;
        let content = match origin {
            TurnOrigin::Queue(_, content) => Some(content),
            _ => self.sdk_content.as_ref(),
        };
        let transcript = turn.history();
        // Captures the signal count synchronously, before any await. A Ctrl-C
        // delivered while an event is being handled is therefore still seen by
        // the next wait, instead of becoming that wait's baseline.
        let mut interrupt = crate::signals::interrupt_scope();

        // Each later turn start re-observes the workspace even when the path
        // did not change, so a branch checkout made elsewhere becomes visible.
        if let Some(guard) = self.coordination.as_ref() {
            guard.request_workspace_refresh(self.workspace.clone());
        }
        let _coordination_activity = CoordinationActivity::new(self.coordination.as_ref());
        self.sdk_cancellable(
            deepseek_code_core::services::lifecycle_events::check_configuration(
                &self.hook_service_context(),
                &self.workspace,
                &self.id,
            ),
        )
        .await?;
        let turn_goal =
            deepseek_code_core::services::session_goals::active(&self.store.db, &self.id)?;
        if let Err(error) = crate::ide_commands::restore(self).await {
            crate::terminal::release_handoff();
            eprintln!("IDE connection unavailable: {error:#}");
            self.ide.disconnect().await;
        }
        {
            use deepseek_code_core::mcp::extension_watch::ExtensionWatch;
            let mut guard = self.extension_watch.lock().await;
            if guard.as_ref().is_some_and(|w| w.workspace != self.workspace) {
                *guard = None;
            }
            let watch = guard.get_or_insert_with(|| ExtensionWatch::new(&self.paths.data_dir, &self.workspace));
            if watch.settle().await {
                crate::compaction::notice("Skills reloaded");
            }
        }
        self.sdk_cancellable(self.reload_plugins()).await?;
        if cli.output_format == OutputFormat::StreamJson {
            let init = self.sdk_init_message().await?;
            crate::sdk_messages::emit_init_once(|| init)?;
        }
        *self.request_launch.lock().unwrap_or_else(|e| e.into_inner()) =
            RequestLaunch::try_from(cli)?;
        self.configure_turn_host(input.is_some())?;
        let compaction_failed = if completion.admitted_message.is_none() {
            crate::session_commands::prepare_turn(
                self,
                self.context_window().await,
                execution_lease.clone(),
                compaction_gate,
                cli.output_format,
            )
            .await?
        } else {
            false
        };
        // Read the history and its compaction boundary in one store view, so the
        // request reports the context it actually sends.
        let (mut history, context_boundary) = self.store.model_history_with_boundary(
            &self.id,
            &self.selected_provider().await?.provider.api_format,
        )?;
        // Keep normal turns prefix-stable for Prompt Cache: only replay an
        // already-persisted microcompact cursor here; advancing microcompact is
        // reserved as a fallback when full/summary compaction fails.
        if compaction_failed {
            if deepseek_code_core::services::compaction::microcompact(
                &self.selected_session()?,
                context_boundary.as_deref(),
                &mut history,
                self.context_window().await,
            )? {
                crate::compaction::notice(
                    "Auto-compact failed; cleared older tool results as fallback to save context.",
                );
            }
        } else {
            deepseek_code_core::services::compaction::replay_saved_microcompact(
                &self.selected_session()?,
                context_boundary.as_deref(),
                &mut history,
            )?;
        }
        let mut chat_request = self.request_template(self.admitted_request_launch()).await?;
        let structured_output = chat_request.response_schema.is_some();
        let cwd = &self.workspace;
        let mut checkpoint = if hook_wake || completion.queued.is_some() {
            None
        } else {
            let user_message_id = match &completion.admitted_message {
                Some(id) => id,
                None => {
                    let id = origin
                        .admit(&self.selected_session()?, prompt, content)
                        .context("Persisting CLI user message")?;
                    history.push(json!({"role":"user","origin":origin.tag(),"id":id,"content":content.cloned().unwrap_or(json!(prompt))}));
                    completion.admitted_message.insert(id)
                }
            };
            match deepseek_code_core::services::checkpoints::capture(
                &self.paths.data_dir,
                &self.id,
                user_message_id,
                cwd,
            ) {
                Ok(capture) => Some(capture),
                Err(error) => {
                    // Outside Git there are no checkpoints by design; say nothing.
                    let not_git = format!("{error:#}").contains("requires a Git worktree");
                    if input.is_some() && !not_git {
                        crate::terminal::release_handoff();
                        eprintln!("Code checkpoint unavailable: {error:#}");
                    }
                    None
                }
            }
        };
        let mut assistant_id = turn.ensure_segment()?;
        if cli.output_format == OutputFormat::StreamJson {
            emit_json(
                &json!({"type":"turn_timing","turn":turn.record(),"assistant_id":assistant_id}),
            )?;
        }
        let interactive_display = input.is_some()
            && cli.output_format == OutputFormat::Text
            && !cli.print
            && !cli.print_short
            && !crate::display_commands::load(self)?.focus;
        let local_terminal = self.prepare_request_host(input.is_some()).await?;
        chat_request.context_boundary = context_boundary;
        chat_request.assistant_message_id = Some(assistant_id.clone());
        chat_request.messages = history;
        chat_request.max_turns = cli.max_turns.map(|limit| {
            let spent = turn_goal.as_ref().map_or_else(
                || self.run_requests(),
                |g| g.model_requests.saturating_sub(g.run_start_requests),
            );
            limit
                .saturating_sub(spent.min(u64::from(u32::MAX)) as u32)
                .max(1)
        });
        if !hook_wake
            && (self.sdk_overrides.prompt_suggestions
                || input.is_some()
                || local_terminal && crate::prompt_suggestion::foreground_worker(self))
            && crate::prompt_suggestion::enabled(&self.paths.data_dir)
        {
            completion.suggestion =
                deepseek_code_core::session_files::suggestion::SuggestionTurn::begin(
                    self.store.db.clone(),
                    &self.id,
                    &turn.record().turn_id,
                    &self.binding_state().model,
                    &self.binding_state().provider_id,
                )
                .ok()
                .flatten()
                .map(|origin| (Default::default(), origin));
        }
        let suggestion_capture = completion
            .suggestion
            .as_ref()
            .map(|(capture, _)| capture.clone());
        let initial_status_bar = if interactive_display {
            Some(crate::session_commands::status_bar(self).await)
        } else {
            None
        };
        let initial_model_label = initial_status_bar
            .as_ref()
            .map(|bar| bar.render_single_line(self.permission_mode()));
        let pinned_prompt = (!crate::background_commands::is_notification(prompt))
            .then(|| prompt.to_owned());
        let mut progress = crate::terminal::live::TurnDisplay::new_with_status_bar(
            interactive_display,
            self.permission_mode(),
            &self.paths.layout().config_file("keybindings.json"),
            crate::repl::recalled_lines(self)?,
            Some(&self.paths.data_dir),
            initial_model_label,
            initial_status_bar,
            pinned_prompt,
            None,
        )?
        .with_workspace(&self.workspace);
        progress.restore_numbers(self)?;
        progress.set_session_context(self, self.selected_session()?);
        if progress.is_live() {
            progress.set_transcript(crate::repl::transcript(self).unwrap_or_default());
            progress.set_todos(crate::background_commands::todo_items(
                &self.paths,
                &self.id,
            ));
        }
        let mut hook_progress = deepseek_code_core::services::hook_progress::subscribe(&self.id);
        progress.hook_snapshot(hook_progress.snapshot());
        let mut side_request: Option<
            std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + '_>>,
        > = None;
        let mut mcp_task: Option<
            std::pin::Pin<
                Box<dyn std::future::Future<Output = crate::mcp_menu::LiveMcpOutcome> + Send + '_>,
            >,
        > = None;
        let mut pending_mcp = std::collections::VecDeque::<crate::mcp_menu::LiveMcpAction>::new();
        // Messages typed during this turn that the model has not read yet.
        let mut pending_inputs = Vec::<String>::new();
        let mut refresh = tokio::time::interval(std::time::Duration::from_secs(1));
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut remote_interrupts = self.remote_interrupts();
        let mut request = Box::pin(self.engine.send_cli_turn(
            chat_request,
            hook_wake,
            execution_lease,
            if hook_wake { None } else { suggestion_capture },
            compaction_gate.clone(),
        ));
        let worker_cancel =
            deepseek_code_core::services::background_sessions::wait_for_cancellation();
        tokio::pin!(worker_cancel);
        let finish_early =
            |progress: &mut crate::terminal::live::TurnDisplay,
             input: &mut Option<TerminalInput>,
             message: &str| {
                for action in progress.finish(Some(message)) {
                    match action {
                        crate::terminal::live::Action::Draft(draft) => {
                            if let Some(reader) = input.as_ref() {
                                reader.restore_draft(draft);
                            }
                        }
                        crate::terminal::live::Action::Submit(queued)
                        | crate::terminal::live::Action::Queue(queued) => {
                            if let Some(reader) = input.as_mut() {
                                reader.queue_prompt(queued);
                            }
                        }
                        _ => {}
                    }
                }
            };
        let mut events = loop {
            tokio::select! {
                biased;
                _ = self.sdk_cancelled() => {
                    self.engine.cancel_turn(&self.id).await;
                    finish_early(&mut progress, input, "Interrupted by SDK host");
                    bail!("Interrupted by SDK host");
                },
                _ = &mut worker_cancel => {
                    finish_early(&mut progress, input, "Background task cancelled before model request");
                    bail!("Background task cancelled before model request");
                },
                _ = remote_interrupts.next() => {
                    self.engine.cancel_turn(&self.id).await;
                    finish_early(&mut progress, input, "Interrupted by Remote Control");
                    bail!("Interrupted by Remote Control");
                },
                _ = interrupt.interrupted() => {
                    // The engine may have spawned its executor before the request
                    // future completed; cancel it so the turn and its owned tools
                    // are cleaned up instead of left running.
                    self.engine.cancel_turn(&self.id).await;
                    finish_early(&mut progress, input, "Interrupted before model request");
                    bail!("Interrupted before model request");
                },
                hooks = hook_progress.changed() => {
                    progress.hook_snapshot(hooks);
                },
                result = &mut request => match result {
                    Ok(events) => break events,
                    Err(error) => {
                        let message = format!("{error:#}");
                        finish_early(&mut progress, input, &message);
                        return Err(error);
                    }
                },
                _ = refresh.tick() => {
                    progress.tick();
                },
                action = progress.action() => {
                    if action.is_none() && crate::signals::terminating() {
                        self.engine.cancel_turn(&self.id).await;
                        finish_early(&mut progress, input, "Interrupted before model request");
                        bail!("Interrupted before model request");
                    }
                    match action.context("Live terminal input closed")? {
                        crate::terminal::live::Action::CyclePermission => {
                            match self.cycle_permission_mode().await {
                                Ok(mode) => progress.set_permission_mode(mode),
                                Err(error) => progress.notice(&format!("Permission mode: {error:#}")),
                            }
                        },
                        crate::terminal::live::Action::Cancel => {
                            self.engine.cancel_turn(&self.id).await;
                            finish_early(&mut progress, input, "Interrupted before model request");
                            bail!("Interrupted before model request");
                        },
                        crate::terminal::live::Action::GoalDecision { .. } => {
                            progress.notice("Goal proposals require the attached session frontend.");
                        },
                        crate::terminal::live::Action::Resume(target) => {
                            if let Some(reader) = input.as_mut() { reader.queue_prompt(format!("/resume {target}")); }
                            progress.notice("The selected session will open after this turn.");
                        },
                        crate::terminal::live::Action::Detach => {
                            progress.notice("This turn is not owned by a background worker.");
                        },
                        crate::terminal::live::Action::Queue(prompt) => {
                            pending_inputs.push(prompt.clone());
                            if let Some(reader) = input.as_mut() { reader.queue_prompt(prompt); }
                        },
                        crate::terminal::live::Action::Submit(prompt) => {
                            if crate::mcp_menu::is_live_mcp_command(&prompt) {
                                let action = crate::mcp_menu::LiveMcpAction::Command(prompt);
                                if mcp_task.is_none() {
                                    mcp_task = Some(Box::pin(crate::mcp_menu::run_live_mcp(self, action)));
                                } else {
                                    pending_mcp.push_back(action);
                                }
                            } else if let Some(message) = crate::session_commands::live_goal_command(self, &prompt)? {
                                progress.notice(&message);
                                progress.set_model_label(&crate::session_commands::model_label(self).await);
                            } else if let Some(message) = crate::session_commands::live_inspection(self, &prompt).await {
                                if !matches!(prompt.trim(), "/effort +" | "/effort -") || !message.starts_with("Reasoning effort:") {
                                    progress.inspection(&prompt, &message);
                                }
                                progress.set_model_label(&crate::session_commands::model_label(self).await);
                            } else if queues_mid_turn(&prompt) {
                                crate::images::share(&self.id, &prompt);
                                self.selected_session()?.enqueue_cli_input(deepseek_code_core::services::input_queue::QueueOrigin::User, &prompt)?;
                                pending_inputs.push(prompt);
                                progress.queued(pending_inputs.clone());
                            } else {
                                if let Some(notice) = crate::session_commands::queued_notice(&prompt) {
                                    progress.notice(&notice);
                                }
                                if let Some(reader) = input.as_mut() { reader.queue_prompt(prompt); }
                            }
                        },
                        crate::terminal::live::Action::BackgroundShell | crate::terminal::live::Action::SendNow => {
                            deepseek_code_core::tools::background_shell::request_background(&self.paths.data_dir, &self.id)?;
                        },
                        crate::terminal::live::Action::EditQueued => {
                            let taken = recall_queued(self, input, &pending_inputs)?;
                            pending_inputs.clear();
                            progress.queued(Vec::new());
                            if !taken.is_empty() { progress.set_draft(&taken.join("\n")); }
                        },
                        crate::terminal::live::Action::Draft(draft) => {
                            if let Some(reader) = input.as_ref() { reader.restore_draft(draft); }
                        },
                        crate::terminal::live::Action::SideQuestion(question) => {
                            if side_request.is_some() {
                                progress.notice("A side question is already running; wait for its answer before sending another.");
                            } else {
                                side_request = Some(Box::pin(async move {
                                    crate::background_commands::side_question(self, &question).await
                                }));
                            }
                        },
                        crate::terminal::live::Action::McpMenu(req) => {
                            let action = crate::mcp_menu::LiveMcpAction::Menu(req);
                            if mcp_task.is_none() {
                                mcp_task = Some(Box::pin(crate::mcp_menu::run_live_mcp(self, action)));
                            } else {
                                pending_mcp.push_back(action);
                            }
                        },
                    }
                },
                answer = async {
                    match side_request.as_mut() {
                        Some(request) => request.await,
                        None => std::future::pending().await,
                    }
                } => {
                    side_request = None;
                    match answer {
                        Ok(answer) => progress.notice(&format!("Side answer:\n{answer}")),
                        Err(error) => progress.notice(&format!("Side question failed: {error:#}")),
                    }
                },
                outcome = async {
                    match mcp_task.as_mut() {
                        Some(task) => task.await,
                        None => std::future::pending().await,
                    }
                } => {
                    mcp_task = None;
                    crate::mcp_menu::apply_live_outcome(&mut progress, outcome);
                    if let Some(next) = pending_mcp.pop_front() {
                        mcp_task = Some(Box::pin(crate::mcp_menu::run_live_mcp(self, next)));
                    }
                },
            }
        };
        let mut text = String::new();
        // Set when a tool runs, so text from the next model round starts on its own paragraph.
        let mut separate_text = false;
        // Where the text after the latest tool call begins. The result
        // reports that final reply, not the narration before earlier tools.
        let mut reply_start = 0;
        let mut separate_thinking = false;
        let mut thinking_text = String::new();
        let mut error = None;
        let mut completed = false;
        let mut stop = None::<String>;
        let mut snapshots = Vec::<Value>::new();
        best_effort_live_write(
            "request",
            crate::session_commands::save_live_requests(self, &[]),
        );
        let mut goal_requests = crate::session_commands::GoalRequests::default();
        let mut observed_plan_boundary =
            deepseek_code_core::services::plan_approval::latest_boundary(&self.store.db, &self.id)?;
        let mut tool_started = std::collections::HashMap::<String, std::time::Instant>::new();
        let mut tool_durations = std::collections::HashMap::<String, u64>::new();
        let mut tools = Vec::<message_repo::ToolCallRow>::new();
        // Notes added to approvals reach the model after the result and are
        // saved apart from it, as the user's words.
        let mut approval_notes = std::collections::HashMap::<String, Vec<String>>::new();
        let mut queued_inputs_by_tool = std::collections::HashMap::<
            String,
            Vec<deepseek_code_core::services::input_queue::DeliveredInput>,
        >::new();
        // The mode chosen with a plan, applied once the engine has approved it.
        let mut plan_mode_after: Option<(String, &'static str)> = None;
        let mut sdk_messages = if cli.output_format == OutputFormat::StreamJson {
            Some(
            crate::sdk_messages::Translator::new(&self.id, cli.include_partial_messages)
                .with_database(self.selected_session()?))
        } else { None };
        // num_turns and permission_denials for the json result, as stream-json reports them.
        let (mut model_rounds, mut round_open, mut denials) = (0u32, false, Vec::<Value>::new());
        // A worker publishes progress for its frontend. A direct print/json owner
        // does too, so a resumed terminal can observe the turn while it runs;
        // only an interactive terminal turn has its own live display.
        let background_transcript =
            std::env::var_os(deepseek_code_core::services::background_sessions::CONTROL_ENV)
                .is_some()
                || input.is_none()
                || cli.output_format != OutputFormat::Text;
        let mut live_transcript = BackgroundTranscript::default();
        let turn_result: Result<()> = async {
            loop {
                let event = tokio::select! {
                    _ = self.sdk_cancelled() => bail!("Interrupted by SDK host"),
                    hooks = hook_progress.changed() => { progress.hook_snapshot(hooks); continue; },
                    event = events.recv() => event.context("Engine stream closed before completion")?,
                    _ = &mut worker_cancel => bail!("Background task cancelled"),
                    _ = remote_interrupts.next() => bail!("Interrupted by Remote Control"),
                    _ = interrupt.interrupted() => bail!("Interrupted"),
                    _ = refresh.tick() => {
                        progress.tick();
                        if background_transcript {
                            best_effort_live_write("transcript", live_transcript.flush(&transcript, &assistant_id, &text, &thinking_text, &tools));
                        }
                        if interactive_display {
                            for notice in crate::background_commands::collect_completed(self)? { progress.background_notice(notice); }
                        }
                        continue;
                    },
                    action = progress.action() => {
                        if action.is_none() && crate::signals::terminating() {
                            bail!("Interrupted");
                        }
                        match action.context("Live terminal input closed")? {
                            crate::terminal::live::Action::CyclePermission => {
                                match self.cycle_permission_mode().await {
                                    Ok(mode) => progress.set_permission_mode(mode),
                                    Err(error) => progress.notice(&format!("Permission mode: {error:#}")),
                                }
                            },
                            crate::terminal::live::Action::Cancel => bail!("Interrupted"),
                            crate::terminal::live::Action::GoalDecision { .. } => progress.notice("Goal proposals require the attached session frontend."),
                            crate::terminal::live::Action::Resume(target) => {
                                if let Some(reader) = input.as_mut() { reader.queue_prompt(format!("/resume {target}")); }
                                progress.notice("The selected session will open after this turn.");
                            },
                            crate::terminal::live::Action::Detach => progress.notice("This turn is not owned by a background worker."),
                            crate::terminal::live::Action::Queue(prompt) => {
                                // Tracked with steered input so a later update keeps it on screen.
                                pending_inputs.push(prompt.clone());
                                if let Some(reader) = input.as_mut() { reader.queue_prompt(prompt); }
                            },
                            crate::terminal::live::Action::Submit(prompt) => {
                                if crate::mcp_menu::is_live_mcp_command(&prompt) {
                                    let action = crate::mcp_menu::LiveMcpAction::Command(prompt);
                                    if mcp_task.is_none() {
                                        mcp_task = Some(Box::pin(crate::mcp_menu::run_live_mcp(self, action)));
                                    } else {
                                        pending_mcp.push_back(action);
                                    }
                                } else if let Some(message) = crate::session_commands::live_goal_command(self, &prompt)? { progress.notice(&message); progress.set_model_label(&crate::session_commands::model_label(self).await); }
                                // Answered here so status never waits for a long tool call.
                                else if let Some(message) = crate::session_commands::live_inspection(self, &prompt).await { if !matches!(prompt.trim(), "/effort +" | "/effort -") || !message.starts_with("Reasoning effort:") { progress.inspection(&prompt, &message); } progress.set_model_label(&crate::session_commands::model_label(self).await); }
                                else if queues_mid_turn(&prompt) {
                                    // As in the reference CLI the model reads it after its next
                                    // tool results, or as the next prompt.
                                    crate::images::share(&self.id, &prompt);
                                    self.selected_session()?.enqueue_cli_input(deepseek_code_core::services::input_queue::QueueOrigin::User, &prompt)?;
                                    pending_inputs.push(prompt);
                                    progress.queued(pending_inputs.clone());
                                }
                                else {
                                    if let Some(notice) = crate::session_commands::queued_notice(&prompt) { progress.notice(&notice); }
                                    if let Some(reader)=input.as_mut() { reader.queue_prompt(prompt); }
                                }
                            },
                            crate::terminal::live::Action::BackgroundShell | crate::terminal::live::Action::SendNow => {
                                deepseek_code_core::tools::background_shell::request_background(&self.paths.data_dir, &self.id)?;
                            },
                            crate::terminal::live::Action::EditQueued => {
                                let taken = recall_queued(self, input, &pending_inputs)?;
                                pending_inputs.clear();
                                progress.queued(Vec::new());
                                if !taken.is_empty() { progress.set_draft(&taken.join("\n")); }
                            },
                            crate::terminal::live::Action::Draft(draft) => if let Some(reader)=input.as_ref() { reader.restore_draft(draft); },
                            crate::terminal::live::Action::SideQuestion(question) => {
                                if side_request.is_some() { progress.notice("A side question is already running; wait for its answer before sending another."); }
                                else { side_request=Some(Box::pin(async move { crate::background_commands::side_question(self,&question).await })); }
                            },
                            crate::terminal::live::Action::McpMenu(req) => {
                                let action = crate::mcp_menu::LiveMcpAction::Menu(req);
                                if mcp_task.is_none() {
                                    mcp_task = Some(Box::pin(crate::mcp_menu::run_live_mcp(self, action)));
                                } else {
                                    pending_mcp.push_back(action);
                                }
                            },
                        }
                        continue;
                    },
                    answer = async { match side_request.as_mut() {Some(request)=>request.await,None=>std::future::pending().await} } => {
                        side_request=None;
                        match answer { Ok(answer)=>progress.notice(&format!("Side answer:\n{answer}")),Err(error)=>progress.notice(&format!("Side question failed: {error:#}")) }
                        continue;
                    },
                    outcome = async { match mcp_task.as_mut() {Some(task)=>task.await,None=>std::future::pending().await} } => {
                        mcp_task=None;
                        crate::mcp_menu::apply_live_outcome(&mut progress, outcome);
                        if let Some(next) = pending_mcp.pop_front() {
                            mcp_task = Some(Box::pin(crate::mcp_menu::run_live_mcp(self, next)));
                        }
                        continue;
                    },
                };
                // Parallel execution reports both the ordinary completion and a
                // pipeline completion. Publish and retain each identical result once.
                if duplicate_tool_result(&event, &tools) {
                    continue;
                }
                if cli.output_format == OutputFormat::StreamJson {
                    if let EngineEvent::CompactionCompleted(report) = &event {
                        crate::compaction::emit_completion(cli.output_format, report)?;
                    } else if let Some(mut value) = event_json_with(&event, self.sdk_overrides.agent_progress_summaries) {
                        if let EngineEvent::ToolUseDone { tool_use_id, .. } = &event {
                            if let Some(ms) = tool_durations.get(tool_use_id) { value["duration_ms"] = json!(ms); }
                        }
                        emit_json(&value)?;
                    }
                }
                if let Some(translator) = sdk_messages.as_mut() { translator.observe(&assistant_id, &event)?; }
                match &event {
                    // A provider may announce one round twice; count it once.
                    EngineEvent::MessageStart { .. } if !round_open => { model_rounds += 1; round_open = true; }
                    EngineEvent::MessageStart { .. } => {}
                    EngineEvent::ToolUseDone { tool_use_id, tool_name, tool_input, output, is_error: true } if crate::sdk_messages::is_permission_denial(output) => {
                        round_open = false;
                        denials.push(json!({"tool_name":tool_name,"tool_use_id":tool_use_id,"tool_input":tool_input}));
                    }
                    EngineEvent::Text(_) | EngineEvent::ToolUseStart { .. } | EngineEvent::ToolUseDone { .. } | EngineEvent::MessageStop { .. } => round_open = false,
                    _ => {}
                }
                // Track pending calls for every host so cancellation can settle
                // them; only background/JSON hosts publish intermediate rows.
                live_transcript.observe(&event, &mut tools);
                if background_transcript {
                    if matches!(&event, EngineEvent::ToolUseStart { .. } | EngineEvent::ToolUseDone { .. } | EngineEvent::PipelineToolResult { .. } | EngineEvent::ToolPermission { .. } | EngineEvent::AskUser { .. }) {
                        best_effort_live_write("transcript", live_transcript.flush(&transcript, &assistant_id, &text, &thinking_text, &tools));
                    }
                }
                match event {
                    EngineEvent::Text(delta) => {
                        let delta = if std::mem::take(&mut separate_text) && !text.is_empty() && !text.ends_with('\n') { format!("\n\n{delta}") } else { delta };
                        text.push_str(&delta);
                        if publish && cli.output_format == OutputFormat::Text {
                            progress.before_text(&delta);
                            if !progress.is_live() {
                                let mut out = crate::terminal_output::stdout_locked();
                                out.write_all(delta.as_bytes()).map_err(crate::terminal_output::stream_write_error)?;
                                out.flush()?;
                            }
                        }
                    },
                    EngineEvent::Thinking(delta) => {
                        if !delta.is_empty() {
                            if std::mem::take(&mut separate_thinking)
                                && !thinking_text.is_empty()
                                && !thinking_text.ends_with('\n')
                            {
                                thinking_text.push_str("\n\n");
                            }
                            thinking_text.push_str(&delta);
                        }
                        progress.record_thinking(&delta);
                        if cli.verbose { progress.before_text(&delta); if !progress.is_live() { eprint!("{delta}"); } }
                        else { progress.thinking(); }
                    },
                    EngineEvent::MessageStart { .. } => {
                        progress.flush_background_notices();
                        separate_thinking = true;
                        progress.set_activity("Composing");
                    },
                    EngineEvent::CompactionNotice(message) => {
                        if cli.output_format != OutputFormat::StreamJson { progress.compaction_notice(&message); }
                    },
                    EngineEvent::CompactionCompleted(report) => {
                        if cli.output_format != OutputFormat::StreamJson {
                            progress.notice(&crate::compaction::compact_output(&report, crate::compaction::terminal_width()));
                            progress.flush_background_notices();
                        }
                    },
                    EngineEvent::OcrProgress(ocr) => {
                        if ocr.done {
                            progress.set_activity("Working");
                        } else {
                            progress.set_activity(&crate::terminal::progress::running_activity(&ocr.message));
                        }
                    },
                    EngineEvent::ResourceAlert(alert) => {
                        progress.notice(&format!("● System resource warning: {}", alert.summary()));
                    },
                    EngineEvent::ContextReset { session_id, boundary_id, assistant_id: reserved, reason } if session_id == self.id => {
                        transcript.save_segment(&assistant_id, SegmentUpdate {
                            placement: SegmentPlacement::Before(&boundary_id), text: Some(&text), thinking: Some(&thinking_text),
                            tools: &tools, origins: Some(&live_transcript.origins), request_links: Some(&live_transcript.request_links),
                            inputs: Some(&queued_inputs_by_tool),
                            snapshots: Some(&json!(snapshots)), ..Default::default()
                        })?;
                        assistant_id = turn.resume_reset_segment(reserved)?;
                        text.clear(); thinking_text.clear(); tools.clear(); snapshots.clear();
                        live_transcript.request_links.clear();
                        separate_thinking = false;
                        if background_transcript { live_transcript = BackgroundTranscript::default(); separate_text = false; }
                        match reason {
                            deepseek_code_core::native_engine::tool_loop::ContextResetReason::PlanApproval => {
                                observed_plan_boundary = Some(boundary_id);
                                progress.notice("Planning context cleared. The approved plan starts a fresh context in this session; prior messages remain archived.");
                            }
                            deepseek_code_core::native_engine::tool_loop::ContextResetReason::AutoCompact => {}
                        }
                        if progress.is_live() {
                            progress.set_status_bar(crate::session_commands::status_bar(self).await);
                        }
                    },
                    EngineEvent::SegmentRollover { session_id, assistant_id: reserved } if session_id == self.id => {
                        transcript.save_segment(&assistant_id, SegmentUpdate {
                            text: Some(&text),
                            thinking: (!thinking_text.is_empty()).then_some(thinking_text.as_str()),
                            tools: &tools,
                            origins: Some(&live_transcript.origins),
                            request_links: Some(&live_transcript.request_links),
                            durations: Some(&tool_durations),
                            inputs: Some(&queued_inputs_by_tool),
                            notes: Some(&approval_notes),
                            snapshots: Some(&json!(snapshots)),
                            ..Default::default()
                        })?;
                        assistant_id = turn.resume_reset_segment(reserved)?;
                        text.clear();
                        reply_start = 0;
                        thinking_text.clear();
                        tools.clear();
                        snapshots.clear();
                        tool_durations.clear();
                        approval_notes.clear();
                        queued_inputs_by_tool.clear();
                        live_transcript = BackgroundTranscript::default();
                        separate_text = false;
                        separate_thinking = false;
                        best_effort_live_write(
                            "request",
                            crate::session_commands::save_live_requests(self, &[]),
                        );
                    },
                    EngineEvent::AgentProgress { session_id, address, agent_type, status, tool_name } => progress.agent_progress(address, &session_id, &agent_type, &status, tool_name.as_deref()),
                    EngineEvent::Usage(value) => {
                        progress.reported_usage(&value);
                        if let Some(used) = value["input_including_cache"]
                            .as_u64()
                            .filter(|used| *used > 0)
                        {
                            progress.update_context_usage(used);
                        }
                    },
                    EngineEvent::Error(message) => { progress.clear(); error = Some(message); },
                    EngineEvent::MessageStop { full_text, stop_reason } => {
                        stop = stop_reason.clone();
                        if structured_output { text = full_text.clone(); reply_start = 0; }
                        if text.is_empty() && !full_text.is_empty() {
                            text = full_text;
                            reply_start = 0;
                            if publish && cli.output_format == OutputFormat::Text {
                                progress.before_text(&text);
                                if !progress.is_live() {
                                    crate::terminal_output::stdout_locked().write_all(text.as_bytes()).map_err(crate::terminal_output::stream_write_error)?;
                                }
                            }
                        }
                        if stop_reason.as_deref().is_some_and(|s| ["error", "panic", "stream_error", "interrupted", "failed", "cancelled", "max_iterations", "budget_warning", "max_tokens", "length", "incomplete"].contains(&s)) {
                            error.get_or_insert_with(|| format!("Turn stopped: {}", stop_reason.unwrap()));
                        }
                        completed = true; break;
                    },
                    EngineEvent::ToolPermission { request_id, tool_use_id, tool_name, input: tool_input } => {
                        progress.clear();
                        let auto = tool_name != "ExitPlanMode" && self.approval_auto_available().await;
                        let mut approval = (tool_name != "ExitPlanMode").then(|| crate::terminal::tool_view::approval(&tool_name, &tool_input, Some(&self.workspace), auto));
                        if let (Some(approval), Some(origin)) = (&mut approval, deepseek_code_core::native_engine::permission_response::toolscript_origin(&request_id)) {
                            approval.question = format!("From ToolScript (parent {})\n{}", origin.parent_tool_use_id, approval.question);
                        }
                        let question = match &approval {
                            Some(approval) => approval.text(),
                            None => format!("Review plan\n{}\n\n{}\n\nApprove this plan and leave plan mode? Implementation will use ask permissions. [y/N]",
                                tool_input["planFilePath"].as_str().unwrap_or(""), tool_input["plan"].as_str().unwrap_or("")),
                        };
                        let mut completion = self.engine.permission_completion(&request_id).await;
                        if *completion.borrow() { continue; }
                        if let Some(sdk) = &self.sdk_permissions {
                            let decision = tokio::select! {
                                biased;
                                _ = self.sdk_cancelled() => bail!("Interrupted by SDK host"),
                                _ = completion.changed() => None,
                                decision = sdk.ask(&request_id, &tool_use_id, &tool_name, &tool_input) => Some(decision?),
                            };
                            if let Some(decision) = decision {
                                let _ = self.engine.resume_with_permission(&request_id, decision).await;
                            } else { sdk.cancel_one(&request_id).await; }
                            progress.set_activity("Working");
                            continue;
                        }
                        // The remote client may answer first; a local answer cancels its prompt.
                        use crate::terminal::tool_view::http_approval;
                        // The remote relay only supports yes/no, not an explicit HTTP scope.
                        let mut remote = self.remote_relay().filter(|_| tool_name != http_approval::TOOL).map(|relay| relay.request_permission(&request_id, &tool_name, &tool_input, &tool_use_id, &question));
                        let (answer, remote_decided) = {
                            let tool = json!({"tool_name": tool_name, "input": tool_input, "tool_use_id": tool_use_id});
                            let answering = async {
                                if let Some(answer) = deepseek_code_core::services::background_sessions::worker_permission(&self.paths.data_dir, &self.id, &request_id, &question, tool).await? { Ok(answer) } else {
                                    if input.is_none() && tool_name == http_approval::TOOL {
                                        return Ok(String::new()); // No interactive scope selection.
                                    }
                                    anyhow::ensure!(input.is_some(), "Tool approval required in non-interactive mode; choose --permission-mode explicitly");
                                    match (&approval, progress.live.as_ref()) {
                                        (Some(approval), Some(live)) => {
                                            let reply = live.choice(approval.lines.clone(), approval.question.clone(), approval.options.clone());
                                            wait_answer(self, &mut progress, input, reply).await
                                        }
                                        _ => turn_answer(self, &mut progress, input, question).await,
                                    }
                                }
                            };
                            tokio::select! {
                                biased;
                                _ = completion.changed() => (None, false),
                                allowed = deepseek_code_core::services::remote_control::remote_decision(&mut remote) => (Some(if allowed { "y".to_owned() } else { "n".to_owned() }), true),
                                answer = answering => (Some(answer?), false),
                            }
                        };
                        if let Some(answer) = answer {
                            use deepseek_code_core::native_engine::permission_response::PermissionResponse;
                            use crate::terminal::tool_view::{Decision, Remember};
                            if tool_name == http_approval::TOOL {
                                let _ = self.engine.resume_with_answer(&request_id, http_approval::answer(&answer).into()).await;
                                progress.set_activity("Working");
                                continue;
                            }
                            let decision = match &approval {
                                Some(approval) => approval.decide(&answer),
                                None => Decision { allowed: ["y", "yes", "1", "\u{662f}", "\u{5141}\u{8bb8}"].contains(&answer.trim().to_lowercase().as_str()), grant: None, note: None },
                            };
                            if matches!(decision.grant, Some(Remember::BashSession | Remember::EditsSession)) {
                                let response = if decision.grant == Some(Remember::EditsSession) {
                                    PermissionResponse::AllowEditsForSession { updated_input: None, note: decision.note.clone() }
                                } else {
                                    PermissionResponse::AllowBashForSession { updated_input: None, note: decision.note.clone() }
                                };
                                let _ = self.engine.resume_with_permission(&request_id, response).await;
                                progress.set_activity("Working");
                                continue;
                            }
                            let commit = match decision.grant.as_ref() {
                                Some(grant) => match crate::permission_commands::remember_commit(self, grant).await {
                                    Ok(commit) => Some((commit, grant.clone())),
                                    Err(error) => { progress.notice(&format!("Approved once; the session grant was not saved: {error:#}")); None },
                                },
                                None => None,
                            };
                            let answer = if decision.allowed { "yes" } else { "no" };
                            if decision.allowed && (commit.is_some() || decision.note.is_some()) {
                                let grant = commit.as_ref().map(|(_, grant)| grant.clone());
                                if let Some(note) = &decision.note {
                                    approval_notes.entry(tool_use_id.clone()).or_default().push(note.clone());
                                }
                                let response = PermissionResponse::Allow { updated_input: None, commit: commit.map(|(commit, _)| commit), note: decision.note.clone() };
                                let _ = self.engine.resume_with_permission(&request_id, response).await;
                                match grant {
                                    Some(Remember::AcceptEdits) => progress.set_permission_mode("accept-edits"),
                                    Some(Remember::Auto) => progress.set_permission_mode("auto"),
                                    Some(Remember::Rule(rule)) => {
                                        if let Err(error) = crate::permission_commands::save_local(self, &rule) {
                                            progress.notice(&format!("Allowed for this session; saving the rule to .claude/settings.local.json failed: {error:#}"));
                                        }
                                    }
                                    None | Some(Remember::BashSession | Remember::EditsSession) => {}
                                }
                            } else if !decision.allowed && !remote_decided && approval.is_some() {
                                // As in the reference CLI: a bare No stops the turn; No with
                                // a note tells the model how to proceed instead.
                                let (message, interrupt) = decision.rejection();
                                let _ = self.engine.resume_with_permission(&request_id, PermissionResponse::Deny { message, interrupt }).await;
                            } else {
                                let _ = self.engine.resume_with_answer(&request_id, answer.into()).await;
                            }
                            if remote_decided {
                                if let Some(reader) = input.as_mut() { reader.dismiss_answer().await?; }
                                progress.notice(&format!("Remote Control {} {tool_name}.", if answer == "yes" { "allowed" } else { "denied" }));
                            }
                        } else if let Some(reader) = input.as_mut() {
                            reader.dismiss_answer().await?;
                        }
                        progress.set_activity("Working");
                    },
                    EngineEvent::AskUser { request_id, tool_use_id, tool_input, question, options } => {
                        progress.clear();
                        if tool_input["subtype"] == "elicitation" {
                            let answer = if let Some(runtime) = &self.sdk_hooks {
                                tokio::select! {
                                    _ = tokio::time::sleep(std::time::Duration::from_secs(295)) => json!({"action":"cancel"}),
                                    result = runtime.broker.request(tool_input.clone()) => result.unwrap_or_else(|_| json!({"action":"cancel"})),
                                }
                            } else {
                                let answer = if let Some(answer) = deepseek_code_core::services::background_sessions::worker_answer(&self.paths.data_dir, &self.id, &request_id, "question", &question).await? {
                                    answer
                                } else if input.is_some() {
                                    tokio::select! {
                                        _ = tokio::time::sleep(std::time::Duration::from_secs(295)) => "cancel".to_owned(),
                                        answer = turn_answer(self, &mut progress, input, question) => answer.unwrap_or_else(|_| "cancel".into()),
                                    }
                                } else { "cancel".into() };
                                deepseek_code_core::mcp::elicitation::user_response(&answer).unwrap_or_else(|error| {
                                    progress.notice(&format!("Invalid elicitation response; cancelled: {error}"));
                                    json!({"action":"cancel"})
                                })
                            };
                            self.engine.resume_with_answer(&request_id, answer.to_string()).await?;
                            progress.set_activity("Composing");
                            continue;
                        }
                        if let Some(sdk) = &self.sdk_permissions {
                            let answer = self.sdk_cancellable(sdk.ask_question(&request_id, &tool_use_id, &question, &tool_input)).await?;
                            if answer.is_none() && tool_input["planApproval"] == true {
                                bail!("SDK host declined the plan review");
                            }
                            self.engine.resume_with_question_answer(&request_id, answer).await?;
                            progress.set_activity("Composing");
                            continue;
                        }
                        if tool_input["planApproval"] == true {
                            // As in the reference CLI: a review menu, from this terminal or
                            // an attached frontend; typed answers keep the 1–4 choices.
                            let plan = tool_input["plan"].as_str().unwrap_or_default().to_owned();
                            let path = tool_input["planFilePath"].as_str().unwrap_or_default().to_owned();
                            let auto = self.auto_mode_available().await;
                            let bypass = tool_input["returnToBypass"] == true;
                            let menu = match deepseek_code_core::services::background_sessions::worker_plan(&self.paths.data_dir, &self.id, &request_id, &question, tool_input.clone()).await? {
                                Some(answer) => answer.strip_prefix("plan:").map(str::to_owned).ok_or(answer),
                                None => match progress.live.as_ref() {
                                    Some(live) if input.is_some() => {
                                        let width = crate::terminal::size().0.saturating_sub(1) as usize;
                                        let view = crate::terminal::plan_view::review(&plan, &path, auto, bypass, width);
                                        let reply = live.plan_choice(view.lines, view.question, view.options, view.footer);
                                        let answer = wait_answer(self, &mut progress, input, reply).await?;
                                        if answer == "edit" {
                                            crate::display_commands::edit_file(std::path::Path::new(&path), "").await?;
                                        }
                                        Ok(answer)
                                    }
                                    _ => Err(String::new()),
                                },
                            };
                            match menu {
                                Ok(answer) => {
                                    let decision = crate::terminal::plan_view::decide(&answer, auto, bypass);
                                    if decision.rejected && progress.is_live() {
                                        let width = crate::terminal::size().0.saturating_sub(1) as usize;
                                        progress.styled_lines(crate::terminal::plan_view::rejected(&plan, width));
                                    }
                                    if let Some(note) = &decision.note {
                                        self.selected_session()?.enqueue_cli_input(deepseek_code_core::services::input_queue::QueueOrigin::User, note)?;
                                    }
                                    self.engine.resume_with_answer(&request_id, decision.engine).await?;
                                    plan_mode_after = decision.mode.map(|mode| (tool_use_id.clone(), mode));
                                    if decision.stop {
                                        bail!("Tool permission interrupted the turn: the user rejected the plan");
                                    }
                                    progress.set_activity("Working");
                                    continue;
                                }
                                // A frontend without the menu answered as text.
                                Err(answer) if !answer.is_empty() => {
                                    self.engine.resume_with_answer(&request_id, answer).await?;
                                    progress.set_activity("Composing");
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                        let prompt = question_prompt(&question, &options, &tool_input);
                        // A worker's frontend gets the options too, to show the menu.
                        let answer = if let Some(answer) = deepseek_code_core::services::background_sessions::worker_question(&self.paths.data_dir, &self.id, &request_id, &prompt, tool_input.clone()).await? {
                            answer
                        } else if let (Some(menu), Some(live), true) = (crate::terminal::question_menu::menu(&question, &tool_input), progress.live.as_ref(), input.is_some()) {
                            let reply = live.question_choice(menu.question.clone(), menu.options.clone(), menu.previews.clone(), menu.multi);
                            menu.answer(&wait_answer(self, &mut progress, input, reply).await?)
                        } else {
                            turn_answer(self, &mut progress, input, prompt).await?
                        };
                        let answer = chosen_options(&answer, &options, tool_input["multiSelect"] == true);
                        self.engine.resume_with_answer(&request_id, answer).await?;
                        progress.set_activity("Composing");
                    },
                    EngineEvent::QueuedInput(delivered) => {
                        // A stream-json host frame steered into this turn is
                        // replayed with its UUID when the model receives it,
                        // rather than when the host sent it.
                        let replay = self
                            .sdk_steered_replays
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .remove(&delivered.origin);
                        if cli.replay_user_messages {
                            if let Some(mut envelope) = replay {
                                envelope["session_id"] = json!(self.id);
                                emit_json(&envelope)?;
                            }
                        }
                        // Kept separate from approval notes and their authorization semantics.
                        // A durable steer item already has its own transcript row,
                        // saved by the handoff, and the stream-json `queued_input`
                        // event reports its delivery; only input with no row of its
                        // own is attached to the preceding tool result.
                        if delivered.message_id.is_none() {
                            if let Some(tool) = tools.last() {
                                let inputs = queued_inputs_by_tool.entry(tool.id.clone()).or_default();
                                inputs.push(delivered.clone());
                                transcript.save_segment(&assistant_id, SegmentUpdate {
                                    text: Some(&text), tools: std::slice::from_ref(tool),
                                    inputs: Some(&queued_inputs_by_tool), ..Default::default()
                                })?;
                            }
                        }
                        let text = delivered.text;
                        if let Some(index) = pending_inputs.iter().position(|pending| *pending == text) { pending_inputs.remove(index); }
                        progress.queued_delivered(&text);
                    },
                    EngineEvent::ToolBodyDuration { tool_use_id, duration_ms } => {
                        tool_durations.insert(tool_use_id, duration_ms);
                    },
                    EngineEvent::ToolUseStart { tool_use_id, tool_name, tool_input, display_title, .. } => {
                        tool_started.entry(tool_use_id.clone()).or_insert_with(std::time::Instant::now);
                        separate_text = true;
                        reply_start = text.len();
                        separate_thinking = true;
                        progress.clear();
                        if cli.verbose && !progress.is_live() { eprintln!("\n[{tool_name}]"); }
                        progress.tool_started_named(&tool_use_id, &tool_name, &tool_input, display_title.as_deref());
                    },
                    EngineEvent::ToolUseDone { tool_use_id, tool_name, tool_input, output, is_error }
                    | EngineEvent::PipelineToolResult { tool_use_id, tool_name, tool_input, output, is_error, .. } => {
                        // The baseline is captured before the turn. Attribute changed paths to
                        // the actual post-hook input, including tools that partially fail.
                        // Dedicated session plans are runtime data, outside code rewind.
                        let plan_document = deepseek_code_core::services::plans::is_document_tool(
                            &self.paths.data_dir, &self.id, &tool_name, &tool_input,
                        );
                        if let Some(capture) = checkpoint.as_mut().filter(|_| !plan_document) {
                            if let Err(error) = capture.record_tool(&tool_name, &tool_input) {
                                progress.notice(&format!("Cannot checkpoint this tool's file: {error:#}"));
                            }
                        }
                        if matches!(tool_name.as_str(), "EnterPlanMode" | "ExitPlanMode") {
                            progress.set_permission_mode(self.permission_mode());
                        }
                        let body_duration = tool_durations.get(&tool_use_id).copied().map(std::time::Duration::from_millis);
                        if let Some(start) = tool_started.remove(&tool_use_id) { tool_durations.entry(tool_use_id.clone()).or_insert_with(|| start.elapsed().as_millis().min(u64::MAX as u128) as u64); }
                        progress.tool_finished_with_duration(&tool_use_id, &tool_name, &tool_input, &output, is_error, body_duration);
                        if let Some((plan_tool, mode)) = plan_mode_after.take() {
                            if plan_tool == tool_use_id && !is_error {
                                match self.set_permission_mode(mode).await {
                                    Ok(()) => progress.set_permission_mode(mode),
                                    Err(error) => progress.notice(&format!("Plan approved; {mode} mode unavailable: {error:#}")),
                                }
                            } else if plan_tool != tool_use_id {
                                plan_mode_after = Some((plan_tool, mode));
                            }
                        }
                        let position = tools.iter().position(|tool| tool.id == tool_use_id);
                        // A legacy/mirrored completion can omit the input. Keep
                        // the richer input already seen for this occurrence
                        // instead of erasing the command/path.
                        let incoming = tool_input.to_string();
                        let input = if tool_input.as_object().is_none_or(|fields| fields.is_empty()) {
                            position
                                .and_then(|position| tools[position].input.clone())
                                .filter(|input| input != "{}" && input != "null")
                                .unwrap_or(incoming)
                        } else {
                            incoming
                        };
                        let row = message_repo::ToolCallRow { id: tool_use_id, message_id: String::new(), name: tool_name, input: Some(input), output: Some(output), is_error, sort_order: position.unwrap_or(tools.len()) as i64 };
                        if let Some(position) = position { tools[position] = row; } else { tools.push(row); }
                    },
                    EngineEvent::RequestSnapshot(snapshot) => {
                        goal_requests.observe(&snapshot);
                        let is_main = snapshot["source"] == "native_engine"
                            || snapshot.get("source").is_none();
                        if is_main {
                            if let Some(used) =
                                deepseek_code_core::request_usage::RequestTokens::from_snapshot(
                                    &snapshot,
                                )
                                .input_including_cache()
                                .filter(|used| *used > 0)
                                .or_else(|| {
                                    snapshot["contextUsage"]["estimated_input_tokens"]
                                        .as_u64()
                                        .filter(|used| *used > 0)
                                })
                            {
                                progress.update_context_usage(used);
                            }
                        }
                        if let Some(old) = snapshots.iter_mut().find(|s| s["id"] == snapshot["id"]) { *old = snapshot; } else { snapshots.push(snapshot); }
                        best_effort_live_write("request", crate::session_commands::save_live_requests(self, &snapshots));
                    },
                    EngineEvent::RequestAttempt(event) => {
                        if let Err(error) = crate::request_attempts::record(&self.paths.data_dir, &self.id, &event) {
                            progress.notice(&format!("Could not save request attempt log: {error}"));
                        }
                        if cli.output_format == OutputFormat::StreamJson { emit_json(&event)?; }
                        if let Some(message) = event["message"].as_str() { progress.notice(message); }
                    },
                    EngineEvent::BudgetWarning { message, .. } => { progress.notice(&message); },
                    _ => {},
                }
            }
            Ok(())
        }.await.inspect_err(|error| completion.remember_stdout_failure(error));
        progress.clear();
        if let Some(translator) = sdk_messages.as_mut() {
            translator.finish()?;
        }
        // Join before persisting; only interruption cancels background hooks.
        if completed && turn_result.is_ok() && error.is_none() {
            self.engine.finish_turn(&self.id).await;
        } else {
            self.engine.cancel_turn(&self.id).await;
        }
        // After joining, drain the last reported snapshots for every frontend.
        {
            while let Ok(event) = events.try_recv() {
                live_transcript.observe(&event, &mut tools);
                match event {
                    EngineEvent::Text(delta) => {
                        if std::mem::take(&mut separate_text)
                            && !text.is_empty()
                            && !text.ends_with('\n')
                        {
                            text.push_str("\n\n");
                        }
                        text.push_str(&delta);
                    }
                    EngineEvent::Thinking(delta) => {
                        if !delta.is_empty() {
                            if std::mem::take(&mut separate_thinking)
                                && !thinking_text.is_empty()
                                && !thinking_text.ends_with('\n')
                            {
                                thinking_text.push_str("\n\n");
                            }
                            thinking_text.push_str(&delta);
                        }
                    }
                    EngineEvent::MessageStart { .. } => separate_thinking = true,
                    EngineEvent::ToolUseStart { .. } => {
                        separate_text = true;
                        separate_thinking = true;
                        reply_start = text.len();
                    }
                    EngineEvent::MessageStop { full_text, .. } => {
                        if structured_output || text.is_empty() {
                            text = full_text;
                            reply_start = 0;
                        }
                    }
                    EngineEvent::ContextReset {
                        session_id,
                        boundary_id,
                        assistant_id: reserved,
                        reason,
                    } if session_id == self.id => {
                        transcript.save_segment(&assistant_id, SegmentUpdate {
                            placement: SegmentPlacement::Before(&boundary_id), text: Some(&text), thinking: Some(&thinking_text),
                            tools: &tools, origins: Some(&live_transcript.origins), request_links: Some(&live_transcript.request_links),
                            inputs: Some(&queued_inputs_by_tool),
                            snapshots: Some(&json!(snapshots)), ..Default::default()
                        })?;
                        assistant_id = turn.resume_reset_segment(reserved)?;
                        text.clear();
                        reply_start = 0;
                        thinking_text.clear();
                        tools.clear();
                        snapshots.clear();
                        live_transcript = BackgroundTranscript::default();
                        separate_text = false;
                        separate_thinking = false;
                        if matches!(
                            reason,
                            deepseek_code_core::native_engine::tool_loop::ContextResetReason::PlanApproval
                        ) {
                            observed_plan_boundary = Some(boundary_id);
                        }
                    }
                    EngineEvent::SegmentRollover {
                        session_id,
                        assistant_id: reserved,
                    } if session_id == self.id => {
                        transcript.save_segment(&assistant_id, SegmentUpdate {
                            text: Some(&text),
                            thinking: (!thinking_text.is_empty()).then_some(thinking_text.as_str()),
                            tools: &tools,
                            origins: Some(&live_transcript.origins),
                            request_links: Some(&live_transcript.request_links),
                            durations: Some(&tool_durations),
                            inputs: Some(&queued_inputs_by_tool),
                            notes: Some(&approval_notes),
                            snapshots: Some(&json!(snapshots)),
                            ..Default::default()
                        })?;
                        assistant_id = turn.resume_reset_segment(reserved)?;
                        text.clear();
                        reply_start = 0;
                        thinking_text.clear();
                        tools.clear();
                        snapshots.clear();
                        tool_durations.clear();
                        approval_notes.clear();
                        queued_inputs_by_tool.clear();
                        live_transcript = BackgroundTranscript::default();
                        separate_text = false;
                        separate_thinking = false;
                    }
                    EngineEvent::RequestSnapshot(snapshot) => {
                        goal_requests.observe(&snapshot);
                        if let Some(old) = snapshots.iter_mut().find(|s| s["id"] == snapshot["id"])
                        {
                            *old = snapshot;
                        } else {
                            snapshots.push(snapshot);
                        }
                    }
                    EngineEvent::QueuedInput(delivered) => {
                        // Durable deliveries already have their own transcript row.
                        if delivered.message_id.is_none() {
                            if let Some(tool) = tools.last() {
                                queued_inputs_by_tool
                                    .entry(tool.id.clone())
                                    .or_default()
                                    .push(delivered);
                            }
                        }
                    }
                    _ => {}
                }
            }
            // The executor has stopped and reported completions have been
            // drained. Only now may unreported calls receive an unknown-outcome
            // error; never overwrite a real result with cancellation bookkeeping.
            if !completed || turn_result.is_err() || error.is_some() {
                live_transcript.finish_interrupted(&mut tools);
            }
            if background_transcript {
                live_transcript.dirty = true;
                best_effort_live_write(
                    "transcript",
                    live_transcript.flush(&transcript,
                        &assistant_id,
                        &text,
                        &thinking_text,
                        &tools,
                    ),
                );
            }
        }
        // Cancellation may happen after the atomic boundary commit but before its event.
        let latest_boundary =
            deepseek_code_core::services::plan_approval::latest_boundary(&self.store.db, &self.id)?;
        if latest_boundary != observed_plan_boundary {
            if let Some(boundary) = latest_boundary {
                transcript.save_segment(&assistant_id, SegmentUpdate {
                            placement: SegmentPlacement::Before(&boundary), text: Some(&text), thinking: Some(&thinking_text),
                            tools: &tools, origins: Some(&live_transcript.origins), request_links: Some(&live_transcript.request_links),
                            inputs: Some(&queued_inputs_by_tool),
                            snapshots: Some(&json!(snapshots)), ..Default::default()
                        })?;
                assistant_id = turn.new_segment()?;
                text.clear();
                reply_start = 0;
                thinking_text.clear();
                tools.clear();
                snapshots.clear();
            }
        }
        if deepseek_code_core::services::background_sessions::worker_directory(
            &self.paths.data_dir,
            &self.id,
        )?
        .is_none()
        {
            if let Err(error) = self.set_permission_mode(self.permission_mode()).await {
                progress.notice(&format!("Could not save permission mode: {error:#}"));
            }
        }
        if let Some(capture) = checkpoint {
            if let Err(error) = deepseek_code_core::services::checkpoints::finish(capture) {
                progress.notice(&format!("Could not save code checkpoint: {error:#}"));
            }
        }
        let transport_cancelled = turn_result.as_ref().err().is_some_and(is_turn_cancel_error);
        if let Err(failure) = &turn_result {
            // Finalization includes the diagnostic in the CLI/SDK result. Keep
            // terminal loss recognizable as a cancellation across that boundary.
            error = Some(if failure.downcast_ref::<io::Error>().is_some_and(crate::terminal_output::is_disconnected)
            {
                format!("Interrupted by terminal loss: {failure}")
            } else {
                failure.to_string()
            });
        }
        if !completed && error.is_none() {
            error = Some("Incomplete response".into());
        }
        transcript.save_segment(&assistant_id, SegmentUpdate {
            text: Some(&text),
            thinking: (!thinking_text.is_empty()).then_some(thinking_text.as_str()),
            tools: &tools, origins: Some(&live_transcript.origins),
            request_links: Some(&live_transcript.request_links),
            durations: Some(&tool_durations), inputs: Some(&queued_inputs_by_tool),
            notes: Some(&approval_notes), snapshots: Some(&json!(snapshots)),
            ..Default::default()
        })?;
        best_effort_live_write(
            "request",
            crate::session_commands::save_live_requests(self, &[]),
        );
        let (tokens, requests, unreported) = goal_requests.usage();
        self.record_run_requests(requests);
        if let Some(goal) = turn_goal {
            deepseek_code_core::services::session_goals::record_turn(
                &self.store.db,
                &self.id,
                &goal.id,
                tokens,
                requests,
                unreported,
            )?;
        }
        let terminal_status =
            if transport_cancelled || error.as_deref().is_some_and(is_turn_cancellation) {
                deepseek_code_core::db::turn_repo::TurnStatus::Cancelled
            } else {
                deepseek_code_core::db::turn_repo::terminal_status(
                    stop.as_deref(),
                    error.is_some() || !completed,
                )
            };
        completion.requests = snapshots.clone();
        completion.status = Some(terminal_status);
        // An abandoned attempt is kept for diagnostics and usage, but the
        // replacement owns this step's outcome: only a non-abandoned failure
        // can describe how the turn ended.
        completion.failure = snapshots
            .iter()
            .rev()
            .filter(|snapshot| snapshot["abandonedForRecovery"] != true)
            .find_map(|snapshot| {
                snapshot
                    .get("failure")
                    .filter(|failure| !failure.is_null())
                    .cloned()
            });
        // A failed print already ended display for this turn. Keep its original
        // error while the remaining finalizers and SessionEnd hook run.
        let fatal_write = completion.stdout_failure.is_some();
        if publish || error.is_some() {
            match cli.output_format {
                OutputFormat::Text => {
                    if !fatal_write && !progress.is_live() && (input.is_none() || !crate::signals::terminating()) {
                        crate::terminal_output::finish_stream_line()
                            .inspect_err(|error| completion.remember_stdout_failure(error))?;
                    }
                }
                _ => {
                    let cost = deepseek_code_core::services::usage::session_cost(
                        &self.store.db,
                        &self.id,
                        &self.paths.read_config()?,
                    )
                    .map(|cost| cost["known_subtotal_usd"].as_f64().unwrap_or(0.0))
                    .unwrap_or(0.0);
                    completion.sdk_result = Some(
                        json!({"type":"result","subtype":crate::sdk_messages::result_subtype(error.as_deref()),"session_id":self.id,"result":final_reply(&text, reply_start),"is_error":error.is_some(),"error":error,"usage":{},
                            "num_turns":sdk_messages.as_ref().map_or(model_rounds, |t| t.turns),"total_cost_usd":cost,
                            "stop_reason":stop,"permission_denials":sdk_messages.as_ref().map_or_else(|| denials.clone(), |t| t.denials.clone()),"uuid":uuid::Uuid::new_v4().to_string(),
                            "structured_output":if error.is_none() && structured_output {serde_json::from_str::<Value>(&text).ok()} else {None}}),
                    );
                }
            }
        }
        if let Some(request) = side_request.take() {
            if error.is_none() {
                progress.set_activity("Main task complete \u{b7} finishing side question");
                tokio::pin!(request);
                loop {
                    tokio::select! {
                        answer = &mut request => {
                            match answer { Ok(answer)=>progress.notice(&format!("Side answer:\n{answer}")),Err(error)=>progress.notice(&format!("Side question failed: {error:#}")) }
                            break;
                        },
                        action = progress.action() => match action {
                            Some(crate::terminal::live::Action::CyclePermission) => {
                                match self.cycle_permission_mode().await { Ok(mode)=>progress.set_permission_mode(mode),Err(error)=>progress.notice(&format!("Permission mode: {error:#}")) }
                            },
                            Some(crate::terminal::live::Action::Cancel)|None => { progress.notice("Side question cancelled."); break; },
                            Some(crate::terminal::live::Action::Submit(prompt) | crate::terminal::live::Action::Queue(prompt)) => if let Some(reader)=input.as_mut() { reader.queue_prompt(prompt); },
                            Some(_) => progress.notice("Finishing the current side question; another can be sent from the next prompt."),
                        },
                        // The turn scope was created before this loop, so a
                        // Ctrl-C handled while an event above was processed is
                        // still observed here.
                        _ = interrupt.interrupted() => break,
                    }
                }
            }
        }
        if progress.is_live() {
            progress.set_running_shells(self.closing_shell_count().await);
            progress.set_running_agents(
                crate::background_commands::running_agents(&self.paths, &self.store.db, &self.id)
                    .len(),
            );
        }
        if error.is_some() {
            progress.finish_interrupted_calls();
        }
        let save_completion = progress.is_live();
        for action in progress.finish(error.as_deref()) {
            if let Some(reader) = input.as_mut() {
                match action {
                    crate::terminal::live::Action::Submit(prompt)
                    | crate::terminal::live::Action::Queue(prompt) => reader.queue_prompt(prompt),
                    crate::terminal::live::Action::SideQuestion(question) => {
                        reader.queue_prompt(format!("/btw {question}"))
                    }
                    crate::terminal::live::Action::Draft(draft) => reader.restore_draft(draft),
                    crate::terminal::live::Action::Resume(target) => reader.queue_prompt(format!("/resume {target}")),
                    crate::terminal::live::Action::CyclePermission => {
                        self.cycle_permission_mode().await?;
                    }
                    // Unread messages were already queued as the next prompts.
                    crate::terminal::live::Action::Cancel
                    | crate::terminal::live::Action::Detach
                    | crate::terminal::live::Action::GoalDecision { .. }
                    | crate::terminal::live::Action::McpMenu(_)
                    | crate::terminal::live::Action::EditQueued
                    | crate::terminal::live::Action::BackgroundShell
                    | crate::terminal::live::Action::SendNow => {}
                }
            }
        }
        if save_completion {
            if let Err(error) = crate::repl::save_completion(self) {
                eprintln!("Could not save turn completion status: {error}");
            }
        }
        // The engine emits its public completion from inside the executor task.
        // Wait for that task to stop before this turn releases the session, so
        // the next turn cannot race the tail of the previous one. A pending
        // result is not completion: the executor still owns the session and a
        // new attempt remains refused until it actually ends.
        match self
            .engine
            .wait_for_executor(&self.id, std::time::Duration::from_secs(30))
            .await
        {
            deepseek_code_core::native_engine::ExecutorWait::Completed => {}
            deepseek_code_core::native_engine::ExecutorWait::Pending => eprintln!(
                "Executor for session {} is still cleaning up; the session remains owned.",
                self.id
            ),
        }
        if fatal_write {
            return turn_result;
        }
        if let Some(error) = error {
            if cli.output_format != OutputFormat::Text {
                return Err(
                    crate::output::ReportedError(format!("{error} (session {})", self.id)).into(),
                );
            }
            bail!("{error} (session {})", self.id);
        }
        Ok(())
    }
}

fn is_turn_cancel_error(error: &anyhow::Error) -> bool {
    is_turn_cancellation(&error.to_string())
        || error.downcast_ref::<io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
            )
        })
}

fn is_turn_cancellation(error: &str) -> bool {
    error.starts_with("Interrupted")
        || error.starts_with("Autocompact interrupted;")
        || error.starts_with("Autocompact task cancelled;")
        || error.starts_with("Background task cancelled")
        || error.starts_with("Tool permission interrupted")
        || error.starts_with("Turn stopped: cancelled")
        || error.starts_with("Turn stopped: interrupted")
        || error == "Live terminal input closed"
        || error == "Terminal answer cancelled"
        || error == "Input closed"
}

/// An AskUserQuestion question as terminal text: the header, then numbered
/// options with their descriptions and previews shown in full, since the
/// terminal prompt has no per-option focus to reveal them on.
fn question_prompt(question: &str, options: &[String], input: &Value) -> String {
    let mut prompt = match input["header"]
        .as_str()
        .filter(|header| !header.trim().is_empty())
    {
        Some(header) => format!("[{header}] {question}"),
        None => question.to_owned(),
    };
    let details = input["options"].as_array();
    for (index, option) in options.iter().enumerate() {
        prompt.push_str(&format!("\n{}. {option}", index + 1));
        let detail = details.and_then(|details| details.get(index));
        if let Some(description) = detail
            .and_then(|d| d["description"].as_str())
            .filter(|d| !d.trim().is_empty())
        {
            prompt.push_str(&format!(" \u{2014} {description}"));
        }
        if let Some(preview) = detail
            .and_then(|d| d["preview"].as_str())
            .filter(|p| !p.trim().is_empty())
        {
            for line in preview.lines() {
                prompt.push_str(&format!("\n     \u{2502} {line}"));
            }
        }
    }
    if input["multiSelect"] == true {
        prompt.push_str(
            "\n(Choose one or more: numbers separated by commas, or type your own answer.)",
        );
    }
    prompt
}

/// Numbers become option labels; several are allowed for multiSelect.
/// Anything else is the user's own answer.
fn chosen_options(answer: &str, options: &[String], multi: bool) -> String {
    let picks: Option<Vec<&String>> = answer
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| options.get(i))
        })
        .collect();
    match picks {
        Some(picks) if !picks.is_empty() && (multi || picks.len() == 1) => picks
            .iter()
            .map(|pick| pick.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        _ => answer.to_owned(),
    }
}

async fn turn_answer(
    session: &Session,
    progress: &mut crate::terminal::live::TurnDisplay,
    input: &mut Option<TerminalInput>,
    question: String,
) -> Result<String> {
    if let Some(live) = progress.live.as_ref() {
        let answer = live.question(question);
        return wait_answer(session, progress, input, answer).await;
    }
    progress.clear();
    let reader = input.as_mut().context(
        "No interactive user is attached; state your assumption and continue or stop before an irreversible action",
    )?;
    eprintln!("\n{question}");
    read_answer(reader).await
}

/// Waits for a live question's reply while handling mode cycling, queued
/// prompts and cancellation.
async fn wait_answer(
    session: &Session,
    progress: &mut crate::terminal::live::TurnDisplay,
    input: &mut Option<TerminalInput>,
    mut answer: tokio::sync::oneshot::Receiver<String>,
) -> Result<String> {
    // Captured before the first poll: this loop handles actions and renders
    // before waiting again, and a signal in that gap must not be lost.
    let mut interrupt = crate::signals::interrupt_scope();
    {
        loop {
            tokio::select! {
                response=&mut answer=>return response.context("Terminal answer cancelled"),
                action=progress.action()=>match action {
                    Some(crate::terminal::live::Action::CyclePermission) => {
                        match session.cycle_permission_mode().await {
                            Ok(mode) => progress.set_permission_mode(mode),
                            Err(error) => progress.notice(&format!("Permission mode: {error:#}")),
                        }
                    },
                    Some(crate::terminal::live::Action::Cancel)|None=>bail!("Interrupted"),
                    Some(crate::terminal::live::Action::Resume(_))=>progress.notice("Answer the pending question before switching sessions."),
                    Some(crate::terminal::live::Action::Detach)=>progress.notice("Answer the pending question before detaching."),
                    Some(crate::terminal::live::Action::GoalDecision { .. })=>progress.notice("Answer the pending question first."),
                    Some(crate::terminal::live::Action::McpMenu(_)|crate::terminal::live::Action::EditQueued|crate::terminal::live::Action::BackgroundShell|crate::terminal::live::Action::SendNow)=>{},
                    Some(crate::terminal::live::Action::Submit(prompt) | crate::terminal::live::Action::Queue(prompt))=>if let Some(reader)=input.as_mut(){reader.queue_prompt(prompt);},
                    Some(crate::terminal::live::Action::SideQuestion(question))=>if let Some(reader)=input.as_mut(){reader.queue_prompt(format!("/btw {question}"));},
                    Some(crate::terminal::live::Action::Draft(draft))=>if let Some(reader)=input.as_ref(){reader.restore_draft(draft);},
                },
                _=interrupt.interrupted()=>bail!("Interrupted"),
            }
        }
    }
}

async fn read_answer(reader: &mut TerminalInput) -> Result<String> {
    tokio::select! { answer = reader.read_answer("") => answer?.context("Input closed"), _ = crate::signals::interrupted() => bail!("Interrupted") }
}

pub(crate) fn emit_json(value: &Value) -> Result<()> {
    if deepseek_code_core::services::session_worker::emit_event(value)? {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)?;
    stdout.flush()?;
    Ok(())
}

/// Plain text typed during a turn goes to the model at its next tool
/// boundary; commands, shell and memory input wait for the turn to end.
pub(crate) fn queues_mid_turn(prompt: &str) -> bool {
    let prompt = prompt.trim_start();
    !prompt.is_empty()
        && !prompt.starts_with('/')
        && !prompt.starts_with('!')
        && !prompt.starts_with("# ")
}

/// A live copy (request accounting or the streaming transcript) is best effort:
/// the turn's final `write_tx` persists the authoritative rows with retries, so a
/// busy or failed live write is logged and skipped instead of ending the turn.
fn best_effort_live_write(what: &str, result: Result<()>) {
    if let Err(error) = result {
        tracing::warn!("Skipped live {what} write: {error:#}");
    }
}

/// Uses the turn's existing rows and IDs; only workers publish intermediate snapshots.
#[derive(Default)]
struct BackgroundTranscript {
    dirty: bool,
    /// Independent argument assembly for streaming deltas, kept out of the row
    /// so a late delta cannot rewrite a completed call's input.
    arguments: std::collections::HashMap<String, String>,
    /// Nested ToolScript calls observed in this turn, keyed by occurrence.
    origins: deepseek_code_core::services::tool_history::ToolOrigins,
    /// `tool_use_id -> (model_request_id, provider_call_id)` observed in this turn.
    request_links: deepseek_code_core::services::tool_history::ToolRequestLinks,
}

impl BackgroundTranscript {
    fn observe(&mut self, event: &EngineEvent, tools: &mut Vec<message_repo::ToolCallRow>) {
        if let EngineEvent::ToolCallRequestLink {
            tool_use_id,
            request_id,
            provider_call_id,
        } = event
        {
            self.request_links.insert(
                tool_use_id.clone(),
                (request_id.clone(), Some(provider_call_id.clone())),
            );
            self.dirty = true;
            return;
        }
        if matches!(
            event,
            EngineEvent::Text(_) | EngineEvent::Thinking(_) | EngineEvent::MessageStop { .. }
        ) {
            self.dirty = true;
            return;
        }
        // The same projector the engine integration tests use, so the real CLI
        // path and the tests persist tool rows and ToolScript origins alike.
        if deepseek_code_core::services::tool_history::apply_event(
            tools,
            &mut self.origins,
            &mut self.arguments,
            event,
        ) {
            self.dirty = true;
        }
    }

    /// Called after the executor is joined and its final events are consumed.
    /// Missing output proves no result was reported, not that no effects ran.
    fn finish_interrupted(&mut self, tools: &mut [message_repo::ToolCallRow]) {
        for tool in tools.iter_mut().filter(|tool| tool.output.is_none()) {
            tool.output = Some(message_repo::UNFINISHED_TOOL_RESULT.to_owned());
            tool.is_error = true;
            self.dirty = true;
        }
    }

    fn flush(
        &mut self,
        history: &ExecutorHistory,
        assistant_id: &str,
        text: &str,
        thinking: &str,
        tools: &[message_repo::ToolCallRow],
    ) -> Result<()> {
        if !self.dirty { return Ok(()); }
        history.save_live_segment(assistant_id, SegmentUpdate {
            text: Some(text), thinking: Some(thinking), tools,
            origins: Some(&self.origins), request_links: Some(&self.request_links), ..Default::default()
        })?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod background_transcript_tests {
    use super::*;

    #[test]
    fn interruption_settles_only_unreported_calls_after_draining_results() {
        let mut live = BackgroundTranscript::default();
        let mut tools: Vec<_> = ["Bash", "Write", "Read", "ApplyPatch"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| message_repo::ToolCallRow {
                id: format!("inv-{index}"),
                message_id: String::new(),
                name: name.into(),
                input: Some("{}".into()),
                output: None,
                is_error: false,
                sort_order: index as i64,
            })
            .collect();
        tools[1].output = Some(String::new()); // Empty is still a real success.
        tools[2].output = Some("Permission denied".into());
        tools[2].is_error = true;
        // A completion already in the event queue wins over the fallback.
        live.observe(
            &EngineEvent::ToolUseDone {
                tool_use_id: "inv-3".into(),
                tool_name: "ApplyPatch".into(),
                tool_input: json!({"patch":"reviewed input"}),
                output: "Actual completed result".into(),
                is_error: false,
            },
            &mut tools,
        );
        let completed = serde_json::to_value(&tools[1..]).unwrap();
        live.dirty = false;
        live.finish_interrupted(&mut tools);
        assert!(live.dirty);
        assert_eq!(tools[0].id, "inv-0");
        assert_eq!(tools[0].input.as_deref(), Some("{}"));
        assert_eq!(
            tools[0].output.as_deref(),
            Some(message_repo::UNFINISHED_TOOL_RESULT)
        );
        assert!(tools[0].is_error);
        assert_eq!(serde_json::to_value(&tools[1..]).unwrap(), completed);
        let settled = serde_json::to_value(&tools).unwrap();
        live.dirty = false;
        live.finish_interrupted(&mut tools);
        assert!(!live.dirty);
        assert_eq!(serde_json::to_value(&tools).unwrap(), settled);
    }

    #[test]
    fn worker_snapshot_retains_full_text_thinking_and_updates_one_tool() {
        let temp = tempfile::tempdir().unwrap();
        let stores=Arc::new(RuntimePaths::new(temp.path().to_owned()).unwrap().open_stores().unwrap());
        let store=deepseek_code_core::runtime::SessionStore::new(stores.clone());
        let session = store.create(temp.path(), "fixture", "fixture").unwrap();
        let assistant = store.append(&session, "assistant", "").unwrap();
        let shard = stores.open_session(&session).unwrap();
        let history = ExecutorHistory::Session(shard.clone());
        let mut live = BackgroundTranscript::default();
        let mut tools = Vec::new();
        let text = "full text ".repeat(2000);
        live.observe(&EngineEvent::Text(text.clone()), &mut tools);
        live.observe(
            &EngineEvent::ToolArgDelta {
                tool_use_id: "call".into(),
                delta: "{\"path\":".into(),
            },
            &mut tools,
        );
        live.flush(&history,
            &assistant,
            &text,
            "private reasoning",
            &tools,
        )
        .unwrap();
        shard.read(|r| {
                let message=r.messages()?.into_iter().find(|m|m.id==assistant).unwrap();
                assert_eq!(message.content, text);
                assert_eq!(message.thinking.as_deref(),Some("private reasoning"));
                let calls = r.tools(&assistant)?;
                assert_eq!(calls[0].input.as_deref(), Some("{\"path\":"));
                Ok(())
            })
            .unwrap();
        let done = EngineEvent::ToolUseDone {
            tool_use_id: "call".into(),
            tool_name: "Read".into(),
            tool_input: json!({"path":"file"}),
            output: "complete".into(),
            is_error: false,
        };
        live.observe(&done, &mut tools);
        live.observe(&done, &mut tools);
        live.flush(&history,
            &assistant,
            &text,
            "private reasoning",
            &tools,
        )
        .unwrap();
        assert!(!live.dirty);
        shard.read(|r| {
                let calls = r.tools(&assistant)?;
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].id, format!("{assistant}:call"));
                assert_eq!(calls[0].output.as_deref(), Some("complete"));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn five_occurrences_persist_five_rows_and_a_mirror_updates_one() {
        let temp = tempfile::tempdir().unwrap();
        let stores=Arc::new(RuntimePaths::new(temp.path().to_owned()).unwrap().open_stores().unwrap());
        let store=deepseek_code_core::runtime::SessionStore::new(stores.clone());
        let session = store.create(temp.path(), "fixture", "fixture").unwrap();
        let assistant = store.append(&session, "assistant", "").unwrap();
        let shard = stores.open_session(&session).unwrap();
        let history = ExecutorHistory::Session(shard.clone());
        let mut live = BackgroundTranscript::default();
        let mut tools = Vec::new();
        for index in 0..5 {
            let (name, input) = if index < 3 {
                (
                    "Bash",
                    json!({"command":format!("printf 'RESULT_{index}'")}),
                )
            } else {
                ("Read", json!({"file_path":format!("file-{index}.txt")}))
            };
            live.observe(
                &EngineEvent::ToolUseDone {
                    tool_use_id: format!("inv-scope-{index}"),
                    tool_name: name.into(),
                    tool_input: input,
                    output: format!("OUT_{index}"),
                    is_error: false,
                },
                &mut tools,
            );
        }
        // A mirrored completion of the same occurrence is not a new execution.
        live.observe(
            &EngineEvent::ToolUseDone {
                tool_use_id: "inv-scope-0".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"printf 'RESULT_0'"}),
                output: "OUT_0".into(),
                is_error: false,
            },
            &mut tools,
        );
        // A changed completion updates its own row without adding one.
        live.observe(
            &EngineEvent::ToolUseDone {
                tool_use_id: "inv-scope-1".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"printf 'RESULT_1'"}),
                output: "UPDATED_1".into(),
                is_error: false,
            },
            &mut tools,
        );
        live.flush(&history, &assistant, "", "", &tools)
            .unwrap();
        shard.read(|r| {
                let calls = r.tools(&assistant)?;
                assert_eq!(calls.len(), 5);
                assert_eq!(
                    calls[0].input.as_deref(),
                    Some(r#"{"command":"printf 'RESULT_0'"}"#)
                );
                assert_eq!(calls[1].output.as_deref(), Some("UPDATED_1"));
                assert_eq!(
                    calls[3].input.as_deref(),
                    Some(r#"{"file_path":"file-3.txt"}"#)
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn legacy_missing_input_completion_keeps_the_start_input() {
        let temp = tempfile::tempdir().unwrap();
        let stores=Arc::new(RuntimePaths::new(temp.path().to_owned()).unwrap().open_stores().unwrap());
        let store=deepseek_code_core::runtime::SessionStore::new(stores.clone());
        let session = store.create(temp.path(), "fixture", "fixture").unwrap();
        let assistant = store.append(&session, "assistant", "").unwrap();
        let shard = stores.open_session(&session).unwrap();
        let history = ExecutorHistory::Session(shard.clone());
        let mut live = BackgroundTranscript::default();
        let mut tools = Vec::new();
        live.observe(
            &EngineEvent::ToolUseStart {
                tool_use_id: "inv-scope-1".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"printf 'RICH_INPUT'"}),
                text_before: String::new(),
                display_title: None,
            },
            &mut tools,
        );
        live.observe(
            &EngineEvent::ToolUseDone {
                tool_use_id: "inv-scope-1".into(),
                tool_name: "Bash".into(),
                tool_input: json!({}),
                output: "RICH_INPUT".into(),
                is_error: false,
            },
            &mut tools,
        );
        live.flush(&history, &assistant, "", "", &tools)
            .unwrap();
        shard.read(|r| {
                let calls = r.tools(&assistant)?;
                assert_eq!(calls.len(), 1);
                assert_eq!(
                    calls[0].input.as_deref(),
                    Some(r#"{"command":"printf 'RICH_INPUT'"}"#)
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn mirrored_pipeline_completion_updates_one_row_with_the_changed_input() {
        let temp = tempfile::tempdir().unwrap();
        let stores=Arc::new(RuntimePaths::new(temp.path().to_owned()).unwrap().open_stores().unwrap());
        let store=deepseek_code_core::runtime::SessionStore::new(stores.clone());
        let session = store.create(temp.path(), "fixture", "fixture").unwrap();
        let assistant = store.append(&session, "assistant", "").unwrap();
        let shard = stores.open_session(&session).unwrap();
        let history = ExecutorHistory::Session(shard.clone());
        let mut live = BackgroundTranscript::default();
        let mut tools = Vec::new();
        live.observe(
            &EngineEvent::ToolUseDone {
                tool_use_id: "inv-scope-1".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"printf 'ORIGINAL'"}),
                output: "ORIGINAL".into(),
                is_error: false,
            },
            &mut tools,
        );
        // Desktop mirrors the same execution through PipelineToolResult.
        live.observe(
            &EngineEvent::PipelineToolResult {
                tool_use_id: "inv-scope-1".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"printf 'ORIGINAL'"}),
                output: "ORIGINAL".into(),
                is_error: false,
                completed_count: 1,
                total_count: 1,
            },
            &mut tools,
        );
        // A changed completion updates the same occurrence instead of adding one.
        live.observe(
            &EngineEvent::PipelineToolResult {
                tool_use_id: "inv-scope-1".into(),
                tool_name: "Bash".into(),
                tool_input: json!({"command":"printf 'REVISED'"}),
                output: "REVISED".into(),
                is_error: false,
                completed_count: 1,
                total_count: 1,
            },
            &mut tools,
        );
        live.flush(&history, &assistant, "", "", &tools)
            .unwrap();
        shard.read(|r| {
                let calls = r.tools(&assistant)?;
                assert_eq!(calls.len(), 1);
                assert_eq!(
                    calls[0].input.as_deref(),
                    Some(r#"{"command":"printf 'REVISED'"}"#)
                );
                assert_eq!(calls[0].output.as_deref(), Some("REVISED"));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn flush_keeps_dirty_when_the_database_is_busy() {
        let temp = tempfile::tempdir().unwrap();
        let stores=Arc::new(RuntimePaths::new(temp.path().to_owned()).unwrap().open_stores().unwrap());
        let store=deepseek_code_core::runtime::SessionStore::new(stores.clone());
        let session = store.create(temp.path(), "fixture", "fixture").unwrap();
        let assistant = store.append(&session, "assistant", "").unwrap();
        let shard = stores.open_session(&session).unwrap();
        let history = ExecutorHistory::Session(shard.clone());
        let mut live = BackgroundTranscript::default();
        let mut tools = Vec::new();
        live.observe(&EngineEvent::Text("streamed".into()), &mut tools);
        // Hold the writer like another process mid-checkpoint would.
        std::thread::scope(|scope| {
            let (entered,ready)=std::sync::mpsc::sync_channel(1);
            let (release,wait)=std::sync::mpsc::sync_channel(1);
            let writer=shard.clone();
            scope.spawn(move ||writer.write(|_|{
                entered.send(()).unwrap();
                wait.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                Ok(())
            }).unwrap());
            ready.recv().unwrap();
            let saved=live.flush(&history,&assistant,"streamed","",&tools);
            release.send(()).unwrap();
            assert!(saved.is_err());
            assert!(live.dirty, "a failed flush must retry on the next tick");
        });
        live.flush(&history, &assistant, "streamed", "", &tools)
            .unwrap();
        assert!(!live.dirty);
        shard.read(|r| {
                let message=r.messages()?.into_iter().find(|m|m.id==assistant).unwrap();
                assert_eq!(message.content, "streamed");
                Ok(())
            })
            .unwrap();
    }
}

fn duplicate_tool_result(event: &EngineEvent, tools: &[message_repo::ToolCallRow]) -> bool {
    let (id, name, input, output, is_error) = match event {
        EngineEvent::ToolUseDone {
            tool_use_id,
            tool_name,
            tool_input,
            output,
            is_error,
        }
        | EngineEvent::PipelineToolResult {
            tool_use_id,
            tool_name,
            tool_input,
            output,
            is_error,
            ..
        } => (tool_use_id, tool_name, tool_input, output, is_error),
        _ => return false,
    };
    tools
        .iter()
        .find(|tool| tool.id == *id)
        .is_some_and(|tool| {
            tool.name == *name
                && tool.is_error == *is_error
                && tool.output.as_deref() == Some(output.as_str())
                && tool.input.as_deref() == Some(input.to_string().as_str())
        })
}

pub(crate) fn event_json(event: &EngineEvent) -> Option<Value> {
    event_json_with(event, false)
}

/// SDK `agentProgressSummaries` adds a concise human-readable summary.
pub(crate) fn event_json_with(event: &EngineEvent, summaries: bool) -> Option<Value> {
    if matches!(event, EngineEvent::SegmentRollover { .. }) {
        return None;
    }
    Some(match event {
        EngineEvent::SegmentRollover { .. } => unreachable!(),
        EngineEvent::ContextReset {
            session_id,
            boundary_id,
            reason,
            ..
        } => {
            let kind = match reason {
                deepseek_code_core::native_engine::tool_loop::ContextResetReason::PlanApproval => {
                    "plan_approval"
                }
                deepseek_code_core::native_engine::tool_loop::ContextResetReason::AutoCompact => {
                    "auto_compact"
                }
            };
            json!({"type":"context_reset","session_id":session_id,"boundary_id":boundary_id,"reason":kind})
        }
        EngineEvent::CompactionNotice(message) => {
            json!({"type":"compaction_notice","message":message})
        }
        EngineEvent::CompactionCompleted(report) => json!({"type":"compaction_notice","message":crate::compaction::completion_report(report)}),
        EngineEvent::OcrProgress(ocr) => json!({
            "type":"ocr_progress",
            "phase":ocr.phase,
            "stage":ocr.stage,
            "current":ocr.current,
            "total":ocr.total,
            "page":ocr.page,
            "backend":ocr.backend,
            "message":ocr.message,
            "done":ocr.done
        }),
        EngineEvent::ResourceAlert(alert) => json!({
            "type":"resource_alert",
            "kind":alert.kind.as_str(),
            "summary":alert.summary(),
            "details":alert.details
        }),
        EngineEvent::Text(delta) => json!({"type":"text","delta":delta}),
        EngineEvent::QueuedInput(input) => {
            json!({"type":"queued_input","text":input.text,"content":input.content,"origin":input.origin})
        }
        EngineEvent::Thinking(delta) => json!({"type":"thinking","delta":delta}),
        EngineEvent::Usage(usage) => json!({"type":"usage","usage":usage}),
        EngineEvent::MessageStart { model } => json!({"type":"message_start","model":model}),
        EngineEvent::AgentProgress {
            address,
            session_id,
            agent_type,
            status,
            tool_name,
        } => {
            let mut value = json!({"type":"agent_progress","session_id":session_id,"agent_type":agent_type,"status":status,"tool_name":tool_name});
            if let Some(address) = address { value["address"] = json!(address); }
            if summaries {
                value["summary"] = json!(match tool_name {
                    Some(tool) => format!("{agent_type}: {status} ({tool})"),
                    None => format!("{agent_type}: {status}"),
                });
            }
            value
        }
        EngineEvent::Error(error) => json!({"type":"error","error":error}),
        EngineEvent::ToolUseStart {
            tool_use_id,
            tool_name,
            tool_input,
            display_title,
            ..
        } => {
            json!({"type":"tool_start","id":tool_use_id,"name":tool_name,"input":tool_input,"display_title":display_title})
        }
        EngineEvent::ToolUseDone {
            tool_use_id,
            tool_name,
            tool_input,
            output,
            is_error,
            ..
        }
        | EngineEvent::PipelineToolResult {
            tool_use_id,
            tool_name,
            tool_input,
            output,
            is_error,
            ..
        } => {
            // The completion carries the authoritative post-hook input. Without
            // it a mirrored/worker completion renders a bare tool name.
            json!({"type":"tool_result","id":tool_use_id,"name":tool_name,"input":tool_input,"output":output,"is_error":is_error})
        }
        EngineEvent::AskUser {
            request_id,
            question,
            options,
            ..
        } => {
            json!({"type":"ask_user","request_id":request_id,"question":question,"options":options})
        }
        EngineEvent::ToolPermission {
            request_id,
            tool_name,
            input,
            ..
        } => json!({"type":"permission","request_id":request_id,"name":tool_name,"input":input}),
        _ => return None,
    })
}

fn next_mode(mode: &str, bypass_available: bool) -> &'static str {
    match mode {
        "ask" => "accept-edits",
        "accept-edits" => "plan",
        "plan" if bypass_available => "bypass",
        "plan" | "bypass" => "auto",
        _ => "ask",
    }
}

#[cfg(test)]
mod event_tests {
    #[test]
    fn questions_show_headers_descriptions_previews_and_take_several_numbers() {
        let options = vec!["Tabs".to_owned(), "Spaces".to_owned(), "Mixed".to_owned()];
        let input = serde_json::json!({"header":"Indent","multiSelect":true,"options":[{"label":"Tabs","description":"One tab per level","preview":"fn a() {\n\tb();\n}"},{"label":"Spaces","description":"Four spaces"},{"label":"Mixed"}]});
        let prompt = super::question_prompt("Which indentation?", &options, &input);
        assert!(prompt.starts_with("[Indent] Which indentation?\n1. Tabs \u{2014} One tab per level\n     \u{2502} fn a() {\n"));
        assert!(prompt.contains("2. Spaces \u{2014} Four spaces\n3. Mixed\n(Choose one or more"));
        assert_eq!(super::chosen_options("1, 3", &options, true), "Tabs, Mixed");
        assert_eq!(super::chosen_options("1, 3", &options, false), "1, 3");
        assert_eq!(super::chosen_options("2", &options, false), "Spaces");
        assert_eq!(super::chosen_options("my own", &options, true), "my own");
        assert_eq!(super::chosen_options("9", &options, false), "9");
    }

    #[test]
    fn only_plain_text_is_read_by_the_running_turn() {
        assert!(super::queues_mid_turn("Also end with BANANA"));
        for waits in ["/compact", "!ls", "# note", "   "] {
            assert!(!super::queues_mid_turn(waits), "{waits}");
        }
    }

    use super::*;

    #[test]
    fn shift_tab_cycles_like_the_reference_cli() {
        let cycle = |bypass| {
            let mut mode = "ask";
            (0..5)
                .map(|_| {
                    mode = super::next_mode(mode, bypass);
                    mode
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            cycle(false),
            ["accept-edits", "plan", "auto", "ask", "accept-edits"]
        );
        assert_eq!(
            cycle(true),
            ["accept-edits", "plan", "bypass", "auto", "ask"]
        );
    }

    #[test]
    fn launch_flags_choose_bypass_and_keep_it_in_the_cycle() {
        let parse = |args: &[&str]| {
            let mut cli =
                Cli::try_parse_with_mode_source(std::iter::once("dcl").chain(args.iter().copied()))
                    .unwrap();
            cli.normalize();
            cli
        };
        let full = parse(&["--full-access"]);
        assert!(
            matches!(full.permission_mode, crate::args::PermissionModeArg::Bypass)
                && full.allow_dangerously_skip_permissions
        );
        let skip = parse(&["--dangerously-skip-permissions"]);
        assert!(skip.allow_dangerously_skip_permissions && !skip.full_access);
        // A worker job keeps the mode in use alongside --full-access.
        let worker = parse(&[
            "--permission-mode",
            "plan",
            "--full-access",
            "--allow-dangerously-skip-permissions",
        ]);
        assert!(
            matches!(worker.permission_mode, crate::args::PermissionModeArg::Plan)
                && worker.full_access
        );
        let default = parse(&[]);
        assert!(default.allow_dangerously_skip_permissions && !default.full_access);
        assert!(matches!(
            default.permission_mode,
            crate::args::PermissionModeArg::Auto
        ));
        assert_eq!(
            next_mode("plan", default.allow_dangerously_skip_permissions),
            "bypass"
        );
    }
    #[test]
    fn duplicate_pipeline_completion_does_not_hide_distinct_results() {
        let saved = vec![message_repo::ToolCallRow {
            id: "read-1".into(),
            message_id: String::new(),
            name: "Read".into(),
            input: Some(json!({"file_path":"a.txt"}).to_string()),
            output: Some("contents".into()),
            is_error: false,
            sort_order: 0,
        }];
        let result =
            |id: &str, path: &str, output: &str, is_error| EngineEvent::PipelineToolResult {
                tool_use_id: id.into(),
                tool_name: "Read".into(),
                tool_input: json!({"file_path":path}),
                output: output.into(),
                is_error,
                completed_count: 1,
                total_count: 1,
            };
        assert!(duplicate_tool_result(
            &result("read-1", "a.txt", "contents", false),
            &saved
        ));
        assert!(!duplicate_tool_result(
            &result("read-2", "a.txt", "contents", false),
            &saved
        ));
        assert!(!duplicate_tool_result(
            &result("read-1", "b.txt", "contents", false),
            &saved
        ));
        assert!(!duplicate_tool_result(
            &result("read-1", "a.txt", "changed", false),
            &saved
        ));
        assert!(!duplicate_tool_result(
            &result("read-1", "a.txt", "contents", true),
            &saved
        ));
        assert!(!duplicate_tool_result(
            &EngineEvent::Text("contents".into()),
            &saved
        ));
    }

    #[test]
    fn tool_result_json_carries_the_authoritative_input() {
        let done = EngineEvent::ToolUseDone {
            tool_use_id: "inv-scope-1".into(),
            tool_name: "Bash".into(),
            tool_input: json!({"command":"printf 'hello'"}),
            output: "hello".into(),
            is_error: false,
        };
        let value = super::event_json(&done).unwrap();
        assert_eq!(value["type"], "tool_result");
        assert_eq!(value["id"], "inv-scope-1");
        assert_eq!(value["input"]["command"], "printf 'hello'");
        // The worker frontend reads `input` from this exact JSON transport.
        assert_eq!(value["input"], json!({"command":"printf 'hello'"}));
        let pipeline = EngineEvent::PipelineToolResult {
            tool_use_id: "inv-scope-2".into(),
            tool_name: "Read".into(),
            tool_input: json!({"file_path":"file.txt"}),
            output: "content".into(),
            is_error: false,
            completed_count: 1,
            total_count: 1,
        };
        assert_eq!(
            super::event_json(&pipeline).unwrap()["input"]["file_path"],
            "file.txt"
        );
    }

    #[tokio::test]
    async fn router_permissions_survive_observer_resume_and_role_change() -> Result<()> {
        use deepseek_code_core::permissions::manager::RouterPolicy;
        use deepseek_code_core::services::permission_updates::Updates;
        let root = tempfile::tempdir()?;
        let paths = RuntimePaths::new(root.path().join("data"))?;
        let selection = || {
            Selection {
            providers: vec![serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":true,"models":[{"id":"fixture","name":"Fixture","enabled":true,"supports_web_search":false,"supports_vision":false}]})).unwrap()],
            provider_id:"fixture".into(), model:"fixture".into(),
        }
        };
        let flags = Cli::try_parse_with_mode_source(["dcl", "--disallowed-tools", "Bash"])?;
        let owner = Session::open(&flags, &paths, selection(), None).await?;
        owner.activate_router_policy()?;
        deepseek_code_core::super_agent::role::set(
            &owner.store.db,
            &owner.id,
            deepseek_code_core::super_agent::Role::Router,
        )?;
        let shard = owner.selected_session()?;
        let lease = Arc::new(shard.acquire_execution()?);
        owner.permissions.own_router_policy(&shard, &lease)?;
        let updates = Updates::new(owner.permissions.clone(), owner.id.clone());
        updates.apply(&json!([{"type":"addRules","destination":"session","behavior":"deny","rules":[{"toolName":"Read"}]},
            {"type":"setMode","destination":"session","mode":"plan"}]))?;
        let published = RouterPolicy::read(&shard)?.unwrap();
        let plain = Cli::try_parse_with_mode_source(["dcl"])?;
        let observer = Session::open(&plain, &paths, selection(), Some(&owner.id)).await?;
        assert_eq!(RouterPolicy::read(&shard)?.as_ref(), Some(&published));
        assert!(observer.set_permission_mode("accept-edits").await.is_err());
        assert_eq!(observer.permission_mode(), "plan");
        observer.close().await?;
        drop(lease);
        let next = Session::open(&plain, &paths, selection(), Some(&owner.id)).await?;
        next.apply_settings_permissions(&plain)?;
        next.permissions
            .own_router_policy(&shard, &Arc::new(shard.acquire_execution()?))?;
        assert_eq!(RouterPolicy::read(&shard)?.as_ref(), Some(&published));
        for name in ["Bash", "Read"] {
            let call = deepseek_code_core::permissions::PermissionContext {
                tool_name: name.into(),
                tool_input: json!({}),
                conversation_id: next.id.clone(),
                workspace_path: None,
                user_id: None,
                mcp_read_only: false,
            };
            assert!(matches!(
                next.permissions.check_permission(&call),
                deepseek_code_core::permissions::PermissionResult::Denied(_)
            ));
        }
        next.close().await?;
        deepseek_code_core::super_agent::role::set(
            &owner.store.db,
            &owner.id,
            deepseek_code_core::super_agent::Role::Agent,
        )?;
        let agent = Session::open(&plain, &paths, selection(), Some(&owner.id)).await?;
        Updates::new(agent.permissions.clone(), agent.id.clone()).apply(
            &json!([{"type":"addRules","destination":"session","behavior":"deny","rules":[{"toolName":"Glob"}]}]),
        )?;
        agent.activate_router_policy()?;
        for tool in ["Bash", "Read", "Glob"] {
            let call = deepseek_code_core::permissions::PermissionContext {
                tool_name: tool.into(),
                tool_input: json!({}),
                conversation_id: agent.id.clone(),
                workspace_path: None,
                user_id: None,
                mcp_read_only: false,
            };
            assert!(
                matches!(
                    agent.permissions.check_permission(&call),
                    deepseek_code_core::permissions::PermissionResult::Denied(_)
                ),
                "{tool}"
            );
        }
        agent.close().await?;
        owner.close().await
    }

    #[tokio::test]
    async fn persisted_permission_mode_restores_unless_explicit_cli_overrides() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let selection = || {
            Selection {
            providers: vec![serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":true,"models":[{"id":"fixture","name":"Fixture","enabled":true,"supports_vision":false,"supports_web_search":false}]})).unwrap()],
            provider_id:"fixture".into(), model:"fixture".into(),
        }
        };
        let cli = Cli::try_parse_with_mode_source(["dcl"]).unwrap();
        let first = Session::open(&cli, &paths, selection(), None)
            .await
            .unwrap();
        first.set_permission_mode("plan").await.unwrap();
        let saved = first.id.clone();
        first.close().await.unwrap();
        let resumed = Session::open(&cli, &paths, selection(), Some(&saved))
            .await
            .unwrap();
        assert_eq!(resumed.permission_mode(), "plan");
        resumed.set_permission_mode("dontAsk").await.unwrap();
        resumed.set_permission_mode("auto").await.unwrap();
        assert_eq!(resumed.permission_mode(), "auto");
        resumed.set_permission_mode("dontAsk").await.unwrap();
        assert_eq!(resumed.permission_mode(), "dont-ask");
        resumed.close().await.unwrap();
        let restored = Session::open(&cli, &paths, selection(), Some(&saved))
            .await
            .unwrap();
        assert_eq!(restored.permission_mode(), "dont-ask");
        restored.cycle_permission_mode().await.unwrap();
        assert_eq!(restored.permission_mode(), "ask");
        restored.close().await.unwrap();
        let explicit =
            Cli::try_parse_with_mode_source(["dcl", "--permission-mode", "ask"]).unwrap();
        let overridden = Session::open(&explicit, &paths, selection(), Some(&saved))
            .await
            .unwrap();
        assert_eq!(overridden.permission_mode(), "ask");
        // Ordinary launches can select bypass without acquiring Full Access.
        overridden.set_permission_mode("bypass").await.unwrap();
        assert_eq!(overridden.permission_mode(), "bypass");
        assert!(!overridden.full_access);
        overridden.close().await.unwrap();
        let explicit = Cli::try_parse_with_mode_source([
            "dcl",
            "--permission-mode",
            "ask",
            "--allow-dangerously-skip-permissions",
        ])
        .unwrap();
        let overridden = Session::open(&explicit, &paths, selection(), Some(&saved))
            .await
            .unwrap();
        overridden.set_permission_mode("bypass").await.unwrap();
        overridden.close().await.unwrap();
        let safe_resume = Session::open(&cli, &paths, selection(), Some(&saved))
            .await
            .unwrap();
        assert_eq!(safe_resume.permission_mode(), "auto");
        safe_resume.close().await.unwrap();
    }

    #[tokio::test]
    async fn plan_command_displays_saved_document_without_leaving_plan_mode() {
        use clap::Parser;
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(directory.path().join("data")).unwrap();
        let provider = serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":true,"models":[{"id":"fixture-model","name":"Fixture","enabled":true,"supports_vision":false,"supports_web_search":false}]})).unwrap();
        let selection = Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "fixture-model".into(),
        };
        let cli = Cli::parse_from(["dcl", "--print", "--permission-mode", "bypass"]);
        let mut session = Session::open(&cli, &paths, selection, None).await.unwrap();
        crate::extended_commands::handle("/plan", "", &paths, &mut session)
            .await
            .unwrap();
        assert_eq!(session.permission_mode(), "plan");
        deepseek_code_core::services::plans::save(
            &paths.data_dir,
            &session.id,
            "# Plan\nUTF-8 检查",
        )
        .unwrap();
        crate::extended_commands::handle("/plan", "", &paths, &mut session)
            .await
            .unwrap();
        assert_eq!(session.permission_mode(), "plan");
        // Tool-driven state changes must be reflected in UI and worker arguments.
        session.permissions.set_mode(PermissionMode::AskPermissions);
        assert_eq!(session.permission_mode(), "ask");
        crate::extended_commands::handle("/plan", "show", &paths, &mut session)
            .await
            .unwrap();
        assert_eq!(session.permission_mode(), "ask");
        let task = crate::extended_commands::plan_task("  add a cache  ", &paths, &mut session)
            .await
            .unwrap();
        assert_eq!(task.as_deref(), Some("add a cache"));
        assert_eq!(session.permission_mode(), "plan");
        // Already planning: the description is reported, never submitted twice.
        assert!(
            crate::extended_commands::plan_task("other task", &paths, &mut session)
                .await
                .unwrap()
                .is_none()
        );
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn resume_another_provider_and_sdk_agent_use_current_transport() {
        use clap::Parser;
        use deepseek_code_core::native_engine::provider_manager::Provider;

        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
        let provider = |id: &str, port, key: &str| -> Provider {
            serde_json::from_value(json!({
                "id": id, "name": id, "enabled": true, "base_url": format!("http://127.0.0.1:{port}"),
                "api_format":"openai", "api_key": key,
                "models":[{"id":"m","name":"m","enabled":true,"supports_web_search":false}]
            })).unwrap()
        };
        let a = provider("a", 1, "a-key");
        let b = provider("b", 2, "b-key");
        let mut session = Session::open(
            &Cli::parse_from(["dcl", "-p"]),
            &paths,
            Selection {
                provider_id: "a".into(),
                model: "m".into(),
                providers: vec![a.clone(), b],
            },
            None,
        )
        .await
        .unwrap();
        let agent = session.sdk_agent_model("b::m[1m]").await.unwrap();
        let target = session.store.create(dir.path(), "m", "b").unwrap();
        let rotated = provider("b", 3, "rotated-key");
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("providers.json"),
            serde_json::to_vec(&[a.clone(), rotated.clone()]).unwrap(),
        )
        .unwrap();
        session.resume_saved(&paths, &target).await.unwrap();
        assert!(session
            .selected_provider()
            .await
            .unwrap()
            .provider
            .same_transport(&rotated));
        let bound = agent.resolve(&*session.providers.lock().await).unwrap();
        assert!(bound.provider.same_transport(&rotated));
        assert_eq!(bound.model.context_window, Some(1_000_000));
        let another = session.store.create(dir.path(), "m", "b").unwrap();
        let rotated_again = provider("b", 4, "new-saved-key");
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("providers.json"),
            serde_json::to_vec(&[&a, &rotated_again]).unwrap(),
        )
        .unwrap();
        session.resume_saved(&paths, &another).await.unwrap();
        assert!(session
            .selected_provider()
            .await
            .unwrap()
            .provider
            .same_transport(&rotated_again));

        // An explicit endpoint owned by b survives a same-provider resume,
        // while a saved key still comes from the current configuration.
        let startup = Cli::parse_from(["dcl", "--base-url", "http://127.0.0.1:5"]);
        let current = session.binding_state();
        let mut providers = current.providers.clone();
        providers.iter_mut().find(|p| p.id == "b").unwrap().base_url = startup.base_url.clone().unwrap();
        session.switch(&paths, Selection { providers, provider_id: "b".into(), model: current.model.clone() }).await.unwrap();
        session.startup_provider = Some(crate::config::StartupProvider::new("b", &startup));
        session.resume_saved(&paths, &target).await.unwrap();
        let selected = session.selected_provider().await.unwrap().provider;
        assert_eq!(selected.base_url, "http://127.0.0.1:5");
        assert_eq!(selected.api_key, "new-saved-key");
        session
            .switch(
                &paths,
                Selection {
                    provider_id: "a".into(),
                    model: "m".into(),
                    providers: vec![a],
                },
            )
            .await
            .unwrap();
        assert!(agent.resolve(&*session.providers.lock().await).is_err());
    }

    #[tokio::test]
    async fn context_suffix_survives_session_switch_resume_and_worker_snapshot() {
        use clap::Parser;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
        let provider=serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"fixture-only","api_format":"openai","enabled":true,"models":[{"id":"flash","name":"Flash","enabled":true,"supports_vision":false,"supports_web_search":false,"context_window":128000}]})).unwrap();
        let selection = Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "flash[1m]".into(),
        };
        let cli = Cli::parse_from(["dcl", "--print"]);
        let mut session = Session::open(&cli, &paths, selection, None).await.unwrap();
        assert_eq!(session.context_window().await, Some(1_000_000));
        assert_eq!(session.binding_state().model, "flash[1m]");
        let resolved = session.selected_provider().await.unwrap();
        assert_eq!(resolved.model.id, "flash");
        let env = crate::background_commands::worker_environment(false, &resolved).unwrap();
        let snapshot: Value = serde_json::from_str(
            &env.iter()
                .find(|(key, _)| key == "DEEPSEEK_CODE_WORKER_MODEL")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(snapshot["id"], "flash");
        assert_eq!(snapshot["context_window"], 1_000_000);
        let saved = session.id.clone();
        session.sdk_set_model("flash").await.unwrap();
        assert_eq!(session.context_window().await, Some(128000));
        session.sdk_set_model("flash[1m]").await.unwrap();
        assert_eq!(session.binding_state().model, "flash[1m]");
        session.resume_saved(&paths, &saved).await.unwrap();
        assert_eq!(session.context_window().await, Some(1_000_000));
        assert_eq!(
            session.store.resume(&saved).unwrap().model.as_deref(),
            Some("flash[1m]")
        );
    }

    /// A second top-level turn for the same session must be rejected at
    /// admission, before it creates a turn record or sends a model request,
    /// even when both turns live in one process as separate Session objects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_second_top_level_turn_is_rejected_before_any_record_or_request() {
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        #[derive(Clone)]
        struct Gate {
            streams: Arc<AtomicUsize>,
            release: Arc<tokio::sync::Semaphore>,
        }
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(directory.path().join("data")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let gate = Gate {
            streams: Arc::default(),
            release: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        let state = gate.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let state = state.clone();
                async move {
                    if body["stream"] == true {
                        state.streams.fetch_add(1, Ordering::SeqCst);
                        // Held until the test has proved the second turn was rejected.
                        let _permit = state.release.acquire().await.unwrap();
                    }
                    (
                        [("content-type", "text/event-stream")],
                        "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider_json = json!({"id":"fixture","name":"Fixture","base_url":format!("http://{address}/v1"),"api_key":"fixture-only","api_format":"openai","enabled":true,"web_search_strategy":null,"models":[{"id":"fixture-model","name":"Fixture","enabled":true,"max_tokens":64,"supports_vision":false,"supports_web_search":false}]});
        let cli = Cli::try_parse_from(["dcl", "--print"]).unwrap();
        let first = Session::open(
            &cli,
            &paths,
            Selection {
                providers: vec![serde_json::from_value(provider_json.clone()).unwrap()],
                provider_id: "fixture".into(),
                model: "fixture-model".into(),
            },
            None,
        )
        .await
        .unwrap();
        let id = first.id.clone();
        // A separate Session object for the same saved session, as a second
        // top-level caller inside this process.
        let second = Session::open(
            &cli,
            &paths,
            Selection {
                providers: vec![serde_json::from_value(provider_json.clone()).unwrap()],
                provider_id: "fixture".into(),
                model: "fixture-model".into(),
            },
            Some(&id),
        )
        .await
        .unwrap();
        let cli_first = Cli::try_parse_from(["dcl", "--print"]).unwrap();
        let mut blocked = Some(first);
        let turn = tokio::spawn(async move {
            blocked
                .as_mut()
                .unwrap()
                .run_turn(
                    &cli_first,
                    "first task",
                    &mut None,
                    super::TurnOrigin::User("first task"),
                )
                .await
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while gate.streams.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the first turn never reached the provider"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let turn_count = || {
            second
                .store
                .db
                .shard_sql(&id, |conn| -> Result<i64> {
                    Ok(conn.query_row(
                        "SELECT COUNT(*) FROM deepseek_code_execution_turns WHERE conversation_id=?1",
                        [&id],
                        |row| row.get(0),
                    )?)
                })
                .unwrap()
                .unwrap()
        };
        let turns_before = turn_count();
        assert!(
            crate::observe::execution_lease_active(&second).unwrap(),
            "the observer must see the lease held by the running turn"
        );
        let error = second
            .run_turn(
                &cli,
                "second task",
                &mut None,
                super::TurnOrigin::User("second task"),
            )
            .await
            .expect_err("a concurrent top-level turn must be rejected");
        let text = format!("{error:#}");
        assert!(
            text.contains("already executing") || text.contains("still running in another process"),
            "unexpected rejection: {text}"
        );
        assert!(!text.contains("lock acquisition failed"), "{text}");
        assert_eq!(
            gate.streams.load(Ordering::SeqCst),
            1,
            "the rejected turn must not request the model"
        );
        let turns_after = turn_count();
        assert_eq!(
            turns_before, turns_after,
            "the rejected turn must not create a turn record"
        );
        assert!(
            !second.store.db.pending_input(&id, |text| {
                text == "second task"
            })
            .unwrap(),
            "the rejected turn persisted its input"
        );
        gate.release.add_permits(1);
        turn.await.unwrap().unwrap();
        // The rejected turn never owned the session; the admitted one released
        // it when it returned.
        second.store.db.open_session(&id).unwrap().acquire_execution().expect("the session is free after the admitted turn");
        second.close().await.unwrap();
        server.abort();
    }

    /// Rapid sequential turns must each run exactly once and release the
    /// session before the next one starts: no turn races the executor's tail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rapid_sequential_turns_each_run_once_and_release_the_session() {
        use clap::Parser;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(directory.path().join("data")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let streams = Arc::new(AtomicUsize::new(0));
        let state = streams.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let state = state.clone();
                async move {
                    if body["stream"] == true {
                        state.fetch_add(1, Ordering::SeqCst);
                    }
                    (
                        [("content-type", "text/event-stream")],
                        "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let provider = serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":format!("http://{address}/v1"),"api_key":"fixture-only","api_format":"openai","enabled":true,"web_search_strategy":null,"models":[{"id":"fixture-model","name":"Fixture","enabled":true,"max_tokens":64,"supports_vision":false,"supports_web_search":false}]})).unwrap();
        let selection = Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "fixture-model".into(),
        };
        let cli = Cli::try_parse_from(["dcl", "--print"]).unwrap();
        let session = Session::open(&cli, &paths, selection, None).await.unwrap();
        let id = session.id.clone();
        for index in 0..6 {
            session
                .run_turn(
                    &cli,
                    &format!("task {index}"),
                    &mut None,
                    super::TurnOrigin::User(&format!("task {index}")),
                )
                .await
                .unwrap_or_else(|error| panic!("turn {index} failed: {error:#}"));
            // The lease is released by the completed turn itself, so the next
            // turn is admitted immediately without waiting or retrying.
            assert!(
                !deepseek_code_core::db::session_store::SessionAccess::select_session(&session.store.db,&id).unwrap().execution_active(&paths.data_dir)
                .unwrap(),
                "turn {index} returned while the session was still owned"
            );
            assert_eq!(
                streams.load(Ordering::SeqCst),
                index + 1,
                "each turn must send exactly one model request"
            );
        }
        let completed = session
            .store
            .db
            .shard_sql(&id, |conn| -> Result<i64> {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM deepseek_code_execution_turns WHERE conversation_id=?1 AND status='completed'",
                    [&id],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
            .unwrap();
        assert_eq!(completed, 6, "every sequential turn is measured");
        session.close().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn mcp_starts_on_first_engine_turn_and_is_reused_by_sdk_turns() {
        use clap::Parser;
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(directory.path().join("data")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let marker = directory.path().join("mcp-starts.txt");
        let script = directory.path().join("mcp.cjs");
        std::fs::write(&script, r#"const fs=require('fs');fs.appendFileSync(process.env.START_MARKER,'start\n');require('readline').createInterface({input:process.stdin}).on('line',line=>{const r=JSON.parse(line);if(r.id!==undefined)process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:r.id,result:{protocolVersion:'2024-11-05',capabilities:{},serverInfo:{name:'fixture',version:'1'},tools:[],resources:[]}})+'\n');});"#).unwrap();
        std::fs::write(paths.data_dir.join("mcp-servers.json"), serde_json::to_vec(&json!({"mcpServers":{"fixture":{"command":"node","args":[script],"enabled":true,"env":{"START_MARKER":marker}}}})).unwrap()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(|| async {
            ([ ("content-type", "text/event-stream") ], "data: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"fixture\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let provider = serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":format!("http://{address}/v1"),"api_key":"fixture-only","api_format":"openai","enabled":true,"web_search_strategy":null,"models":[{"id":"fixture-model","name":"Fixture","enabled":true,"max_tokens":64,"supports_vision":false,"supports_web_search":false}]})).unwrap();
        let selection = Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "fixture-model".into(),
        };
        let cli =
            Cli::try_parse_from(["dcl", "--print", "--output-format", "stream-json"]).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let id = store
            .create(directory.path(), "fixture-model", "fixture")
            .unwrap();
        let session = Session::open(&cli, &paths, selection, Some(&id))
            .await
            .unwrap();
        assert!(
            !marker.exists(),
            "opening the foreground must not start MCP children"
        );
        let mut session = session;
        crate::sdk_operations::handle(&mut session, &json!({"subtype":"reload_plugins"}))
            .await.unwrap().unwrap();
        assert!(session.mcp_ready.get().is_none());
        assert!(
            !marker.exists(),
            "metadata refresh must not start unused MCP children"
        );
        for prompt in ["first SDK turn", "second SDK turn"] {
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                session.run_turn(&cli, prompt, &mut None, super::TurnOrigin::User(prompt)),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(std::fs::read_to_string(&marker).unwrap(), "start\n");
        }
        // A resumed SDK session may have initialized the shared manager before
        // detaching from its previous conversation.
        session.reset_local_mcp().await.unwrap();
        session.reload_plugins().await.unwrap();
        assert!(session.mcp_ready.get().is_none());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "start\n");
        session.close().await.unwrap();
        server.abort();
    }

    #[test]
    fn agent_progress_summaries_are_opt_in() {
        let event = EngineEvent::AgentProgress {
            address: None,
            session_id: "child-42".into(),
            agent_type: "reviewer".into(),
            status: "running".into(),
            tool_name: Some("Read".into()),
        };
        assert_eq!(
            event_json_with(&event, true).unwrap()["summary"],
            "reviewer: running (Read)"
        );
        assert!(event_json_with(&event, false)
            .unwrap()
            .get("summary")
            .is_none());
    }

    #[test]
    fn agent_progress_json_preserves_real_session_status() {
        let value = event_json(&EngineEvent::AgentProgress {
            address: None,
            session_id: "child-42".into(),
            agent_type: "reviewer".into(),
            status: "tool_failed".into(),
            tool_name: Some("Read".into()),
        })
        .unwrap();
        assert_eq!(
            value,
            json!({
                "type": "agent_progress", "session_id": "child-42",
                "agent_type": "reviewer", "status": "tool_failed", "tool_name": "Read"
            })
        );
    }

    /// Runs the isolated incarnation fixture in its own process: the fixture
    /// changes the process working directory, which must not leak into the
    /// shared test runner. The helper's result is this test's result.
    #[cfg(target_os = "linux")]
    #[test]
    fn registry_resume_replaces_incarnation() {
        let dir = tempfile::tempdir().unwrap();
        let nonce = uuid::Uuid::new_v4().to_string();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session::event_tests::lc_registry_session_workspace_helper",
                "--ignored",
                "--test-threads=1",
            ])
            .env("DCL_LC_SESSION_FIXTURE", dir.path())
            .env("DCL_LC_SESSION_NONCE", &nonce)
            .env_remove("DEEPSEEK_CODE_COORDINATION_DIR")
            .env_remove("DEEPSEEK_CODE_DATA_DIR")
            .output()
            .expect("the isolated fixture process starts");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "the isolated fixture failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("session::event_tests::lc_registry_session_workspace_helper")
                && stdout.contains("1 passed"),
            "the exact helper ran once: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A successful resume closes the old incarnation and publishes a fresh one
    /// for the new id and workspace; a failed resume keeps the current row.
    /// A workspace change is only requested for the registry worker to observe.
    ///
    /// Infrastructure for the parent test above, never an acceptance test.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "process helper: run by registry_resume_replaces_incarnation"]
    async fn lc_registry_session_workspace_helper() {
        use clap::Parser;
        use deepseek_code_core::services::local_coordination::{
            CoordinationPaths, Lifecycle, Store,
        };

        let dir = std::path::PathBuf::from(
            std::env::var_os("DCL_LC_SESSION_FIXTURE").expect("isolated fixture directory"),
        );
        assert!(
            std::env::var_os("DCL_LC_SESSION_NONCE").is_some(),
            "the fixture was started with a private nonce"
        );
        let paths = RuntimePaths::new(dir.join("data")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("settings.json"),
            r#"{"localCoordination":{"enabled":true,"registry":true}}"#,
        )
        .unwrap();
        let root = dir.join("coord");
        let cli = Cli::parse_from(["dcl", "--print", "--coordination-dir", root.to_str().unwrap()]);
        let provider = serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":true,"models":[{"id":"fixture","name":"Fixture","enabled":true,"supports_vision":false,"supports_web_search":false}]})).unwrap();
        let selection = Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "fixture".into(),
        };
        let first_workspace = dir.join("first");
        let second_workspace = dir.join("second");
        let third_workspace = dir.join("third");
        for workspace in [&first_workspace, &second_workspace, &third_workspace] {
            std::fs::create_dir_all(workspace).unwrap();
        }
        let store = SessionStore::new(paths.open_database().unwrap());
        let first = store
            .create(&first_workspace, "fixture", "fixture")
            .unwrap();
        let second = store
            .create(&second_workspace, "fixture", "fixture")
            .unwrap();
        let rows = || {
            let paths = CoordinationPaths { root: root.clone() };
            Store::open_read(&paths)
                .unwrap()
                .map(|store| store.rows(100).unwrap())
                .unwrap_or_default()
        };

        let mut session = Session::open(&cli, &paths, selection, Some(&first))
            .await
            .unwrap();
        // Opening has no registry side effect; startup publishes explicitly.
        assert!(session.coordination.is_none());
        let prepared =
            crate::local_coordination::prepare_startup(&cli, &paths, Some(dir.as_path())).await;
        assert!(prepared.enabled, "the fixture opts in");
        session.activate_coordination(prepared).await;
        assert_eq!(
            session.workspace.canonicalize().unwrap(),
            first_workspace.canonicalize().unwrap()
        );
        let first_instance = session
            .coordination
            .as_ref()
            .expect("the session registered")
            .instance_id()
            .to_owned();
        let first_row = rows()
            .into_iter()
            .find(|row| row.instance_id == first_instance)
            .expect("the first incarnation is stored");
        assert_eq!(first_row.session_id.as_deref(), Some(first.as_str()));
        assert_eq!(first_row.lifecycle, Lifecycle::Open);

        // A successful saved resume replaces the old incarnation.
        session.resume_saved(&paths, &second).await.unwrap();
        assert_eq!(session.id, second);
        assert_eq!(
            session.workspace.canonicalize().unwrap(),
            second_workspace.canonicalize().unwrap()
        );
        let second_instance = session
            .coordination
            .as_ref()
            .expect("the resumed session registered")
            .instance_id()
            .to_owned();
        assert_ne!(first_instance, second_instance, "a resume is a new incarnation");
        let stored = rows();
        let closed = stored
            .iter()
            .find(|row| row.instance_id == first_instance)
            .expect("the old row is retained");
        assert_eq!(closed.lifecycle, Lifecycle::Closed);
        let fresh = stored
            .iter()
            .find(|row| row.instance_id == second_instance)
            .expect("the fresh row exists");
        assert_eq!(fresh.session_id.as_deref(), Some(second.as_str()));
        assert_eq!(fresh.lifecycle, Lifecycle::Open);
        assert_eq!(
            fresh.workspace.to_path().unwrap().canonicalize().unwrap(),
            second_workspace.canonicalize().unwrap()
        );

        // A failed resume preserves the current guard and its open row.
        assert!(session
            .resume_saved(&paths, &uuid::Uuid::new_v4().to_string())
            .await
            .is_err());
        assert_eq!(
            session.coordination.as_ref().unwrap().instance_id(),
            second_instance
        );
        assert!(rows()
            .iter()
            .any(|row| row.instance_id == second_instance && row.lifecycle == Lifecycle::Open));

        // A changed workspace asks the registry worker to observe it.
        session
            .store
            .db
            .directory_sql(|conn| {
                conn.execute(
                    "INSERT INTO deepseek_code_conversation_worktrees (conversation_id, project_id, source_path, repo_path, path, branch) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![
                        session.id,
                        "round06-project",
                        second_workspace.display().to_string(),
                        second_workspace.display().to_string(),
                        third_workspace.display().to_string(),
                        "round06"
                    ],
                )
            })
            .unwrap()
            .unwrap();
        let original_cwd = std::env::current_dir().unwrap();
        session.sync_workspace().unwrap();
        std::env::set_current_dir(&original_cwd).unwrap();
        assert_eq!(session.workspace, third_workspace);
        let expected = third_workspace.canonicalize().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let observed = rows()
                .into_iter()
                .find(|row| row.instance_id == second_instance)
                .and_then(|row| row.workspace.to_path().ok())
                .and_then(|path| path.canonicalize().ok());
            if observed.as_deref() == Some(expected.as_path()) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the registry never observed the changed workspace"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        // Normal teardown closes the final frontend row.
        session.close_coordination().await;
        assert!(session.coordination.is_none());
        assert!(rows()
            .iter()
            .any(|row| row.instance_id == second_instance && row.lifecycle == Lifecycle::Closed));
    }

    fn fixture_selection() -> Selection {
        let provider = serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":true,"models":[{"id":"fixture","name":"Fixture","enabled":true,"supports_vision":false,"supports_web_search":false}]})).unwrap();
        Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "fixture".into(),
        }
    }

    #[tokio::test]
    async fn model_context_edit_refreshes_only_the_active_binding() -> Result<()> {
        let root = tempfile::tempdir()?;
        let paths = RuntimePaths::new(root.path().join("data"))?;
        let cli = Cli::try_parse_with_mode_source(["dcl"])?;
        let mut session = Session::open(&cli, &paths, fixture_selection(), None).await?;
        let initial = session.binding_state();
        for (provider, model) in [("other", "fixture"), ("fixture", "other")] {
            session
                .refresh_model_context(provider, model, Some(123))
                .await?;
        }
        assert_eq!(session.binding_state().generation, initial.generation);
        session
            .refresh_model_context("fixture", "fixture", Some(1_050_000))
            .await?;
        assert_eq!(session.context_window().await, Some(1_050_000));
        session
            .refresh_model_context("fixture", "fixture", None)
            .await?;
        assert_eq!(session.context_window().await, None);
        session.close().await
    }

    /// An opted-in data directory plus the explicit absolute coordination root.
    #[cfg(target_os = "linux")]
    fn lc_fixture(
        dir: &std::path::Path,
        enabled: bool,
    ) -> (RuntimePaths, Cli, std::path::PathBuf) {
        use clap::Parser;
        let paths = RuntimePaths::new(dir.join("data")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        lc_set_enabled(&paths, enabled);
        let root = dir.join("coord");
        let cli = Cli::parse_from(["dcl", "--print", "--coordination-dir", root.to_str().unwrap()]);
        (paths, cli, root)
    }

    #[cfg(target_os = "linux")]
    fn lc_set_enabled(paths: &RuntimePaths, enabled: bool) {
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("settings.json"),
            format!(r#"{{"localCoordination":{{"enabled":{enabled},"registry":true}}}}"#),
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn lc_rows(
        root: &std::path::Path,
    ) -> Vec<deepseek_code_core::services::local_coordination::Registration> {
        let paths = deepseek_code_core::services::local_coordination::CoordinationPaths {
            root: root.to_path_buf(),
        };
        deepseek_code_core::services::local_coordination::Store::open_read(&paths)
            .unwrap()
            .map(|store| store.rows(100).unwrap())
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    fn lc_owner_files(root: &std::path::Path) -> usize {
        std::fs::read_dir(root.join("owners"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    /// Open one saved conversation and publish it, as startup does.
    #[cfg(target_os = "linux")]
    async fn lc_open(
        cli: &Cli,
        paths: &RuntimePaths,
        id: &str,
        dir: &std::path::Path,
    ) -> Session {
        let mut session = Session::open(cli, paths, fixture_selection(), Some(id))
            .await
            .unwrap();
        let prepared = crate::local_coordination::prepare_startup(cli, paths, Some(dir)).await;
        assert!(prepared.enabled, "the fixture opts in");
        session.activate_coordination(prepared).await;
        assert!(session.coordination.is_some(), "the fixture registered");
        session
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn resume_rejects_target_replaced_during_end_hook() -> Result<()> {
        resume_during_end_hook(true).await
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn resume_installs_workspace_rebound_during_end_hook() -> Result<()> {
        resume_during_end_hook(false).await
    }

    #[cfg(target_os = "linux")]
    async fn resume_during_end_hook(replace: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (paths, cli, _) = lc_fixture(dir.path(), true);
        let store = SessionStore::new(paths.open_database()?);
        let workspaces = ["first", "selected", "replacement"].map(|name| dir.path().join(name));
        for workspace in &workspaces {
            std::fs::create_dir(workspace)?;
        }
        let first = store.create(&workspaces[0], "fixture", "fixture")?;
        let second = store.create(&workspaces[1], "fixture", "fixture")?;
        let mut session = lc_open(&cli, &paths, &first, dir.path()).await;
        session.lifecycle_owned = true;
        let entered = dir.path().join("hook-entered");
        let release = dir.path().join("hook-release");
        deepseek_code_core::data_layout::write_config_file(paths.layout().config_file("settings.json"), json!({
            "localCoordination":{"enabled":true,"registry":true},
            "hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":format!(
                "touch '{}' && while [ ! -e '{}' ]; do sleep 0.02; done",entered.display(),release.display())}]}]}
        }).to_string())?;
        let change = async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !entered.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await?;
            if replace {
                store.db.open_session(&second)?.delete()?;
                store.create_with_id(&workspaces[2], "fixture", "fixture", &second)?;
            } else {
                let other = store.create(&workspaces[2], "fixture", "fixture")?;
                let project = store.db.resume_code(&other)?.1.project_id.unwrap();
                store.db.open_session(&second)?.edit_conversation(&json!({"project_id":project}))?;
            }
            std::fs::write(release, "")?;
            Ok::<_, anyhow::Error>(())
        };
        let (resume, changed) = tokio::join!(session.resume_saved(&paths, &second), change);
        changed?;
        if replace {
            assert!(resume.is_err());
            assert_eq!(session.id, first);
            assert_eq!(session.workspace, workspaces[0]);
            assert!(
                deepseek_code_core::services::session_permission_mode::load(&store.db, &second)?
                    .is_none()
            );
        } else {
            resume?;
            assert_eq!(session.id, second);
            assert_eq!(session.workspace, workspaces[2]);
        }
        session.close_coordination().await;
        Ok(())
    }

    /// A permission write for the target fails before the commit, so the old ID,
    /// workspace, provider and guard stay aligned with the still-open row.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn registry_resume_permission_write_failure_preserves_incarnation() {
        use deepseek_code_core::services::local_coordination::Lifecycle;

        let dir = tempfile::tempdir().unwrap();
        let (paths, cli, root) = lc_fixture(dir.path(), true);
        let first_workspace = dir.path().join("first");
        let second_workspace = dir.path().join("second");
        for workspace in [&first_workspace, &second_workspace] {
            std::fs::create_dir_all(workspace).unwrap();
        }
        let store = SessionStore::new(paths.open_database().unwrap());
        let first = store.create(&first_workspace, "fixture", "fixture").unwrap();
        let second = store
            .create(&second_workspace, "fixture", "fixture")
            .unwrap();

        let mut session = lc_open(&cli, &paths, &first, dir.path()).await;
        let guard = session
            .coordination
            .as_ref()
            .unwrap()
            .instance_id()
            .to_owned();
        let waiting = session.waiting_for_continue();
        // The durable mode write is the last fallible step before the commit.
        session
            .store
            .db
            .shard_sql(&second, |conn| {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER lc_fixture_permission BEFORE INSERT ON deepseek_code_peripheral_settings \
                     WHEN NEW.key='cli.permission-mode.{second}' \
                     BEGIN SELECT RAISE(ABORT,'fixture permission write'); END;"
                ))
            })
            .unwrap()
            .unwrap();

        let error = session
            .resume_saved(&paths, &second)
            .await
            .expect_err("the fixture write fails");
        assert!(
            format!("{error:#}").contains("fixture permission write"),
            "{error:#}"
        );
        assert_eq!(session.id, first, "the old identity is kept");
        assert_eq!(session.binding_state().provider_id, "fixture");
        assert_eq!(session.binding_state().model, "fixture");
        assert_eq!(
            session.workspace.canonicalize().unwrap(),
            first_workspace.canonicalize().unwrap()
        );
        assert_eq!(
            session.waiting_for_continue(),
            waiting,
            "the waiting state is unchanged"
        );
        assert_eq!(session.coordination.as_ref().unwrap().instance_id(), guard);
        let rows = lc_rows(&root);
        assert!(rows
            .iter()
            .any(|row| row.instance_id == guard && row.lifecycle == Lifecycle::Open));
        assert!(
            !rows
                .iter()
                .any(|row| row.session_id.as_deref() == Some(second.as_str())),
            "no target row was published"
        );

        // Without the fault the same resume commits a fresh incarnation.
        session
            .store
            .db
            .shard_sql(&second, |conn| conn.execute_batch("DROP TRIGGER lc_fixture_permission"))
            .unwrap()
            .unwrap();
        session.resume_saved(&paths, &second).await.unwrap();
        assert_eq!(session.id, second);
        let fresh = session
            .coordination
            .as_ref()
            .expect("the resumed session registered")
            .instance_id()
            .to_owned();
        assert_ne!(fresh, guard);
        let rows = lc_rows(&root);
        assert!(rows
            .iter()
            .any(|row| row.instance_id == guard && row.lifecycle == Lifecycle::Closed));
        assert!(rows
            .iter()
            .any(|row| row.instance_id == fresh && row.lifecycle == Lifecycle::Open));
        session.close_coordination().await;
        assert!(lc_rows(&root)
            .iter()
            .any(|row| row.instance_id == fresh && row.lifecycle == Lifecycle::Closed));
    }

    /// A target whose hook configuration cannot be read fails the preflight, so
    /// the old lifecycle owner, identity and guard are untouched; once the
    /// fixture is restored the same transition commits and runs hooks once.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn registry_resume_hook_preflight_failure_preserves_incarnation() {
        use deepseek_code_core::services::local_coordination::Lifecycle;

        let dir = tempfile::tempdir().unwrap();
        let (paths, cli, root) = lc_fixture(dir.path(), true);
        let first_workspace = dir.path().join("first");
        let second_workspace = dir.path().join("second");
        for workspace in [&first_workspace, &second_workspace] {
            std::fs::create_dir_all(workspace).unwrap();
        }
        let marker = dir.path().join("hook-runs");
        deepseek_code_core::data_layout::write_config_file(
            paths.layout().config_file("settings.json"),
            serde_json::json!({
                "localCoordination": {"enabled": true, "registry": true},
                "hooks": {"SessionStart": [{"hooks": [{
                    "type": "command",
                    "command": format!("printf x >> '{}'", marker.display())
                }]}]}
            })
            .to_string(),
        )
        .unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let first = store.create(&first_workspace, "fixture", "fixture").unwrap();
        let second = store
            .create(&second_workspace, "fixture", "fixture")
            .unwrap();

        let mut session = lc_open(&cli, &paths, &first, dir.path()).await;
        let guard = session
            .coordination
            .as_ref()
            .unwrap()
            .instance_id()
            .to_owned();
        // Stand in for a host that already owns this conversation's lifecycle.
        session.lifecycle_owned = true;

        // A directory where the settings file belongs makes the read fail.
        std::fs::create_dir_all(second_workspace.join(".claude/settings.json")).unwrap();
        let error = session
            .resume_saved(&paths, &second)
            .await
            .expect_err("the preflight read fails");
        assert!(
            format!("{error:#}").contains("settings.json"),
            "{error:#}"
        );
        assert_eq!(session.id, first, "the old identity is kept");
        assert_eq!(
            session.workspace.canonicalize().unwrap(),
            first_workspace.canonicalize().unwrap()
        );
        assert!(session.lifecycle_owned, "the old lifecycle is still owned");
        assert_eq!(session.coordination.as_ref().unwrap().instance_id(), guard);
        assert!(
            !lc_rows(&root)
                .iter()
                .any(|row| row.session_id.as_deref() == Some(second.as_str())),
            "no target row was published"
        );
        assert!(!marker.exists(), "no hook ran before the commit");

        // Restore the fixture: the transition commits and runs hooks exactly once.
        std::fs::remove_dir_all(second_workspace.join(".claude/settings.json")).unwrap();
        session.resume_saved(&paths, &second).await.unwrap();
        assert_eq!(session.id, second);
        assert_eq!(std::fs::read(&marker).unwrap(), b"x", "SessionStart ran once");
        assert!(session.lifecycle_owned);
        let rows = lc_rows(&root);
        assert!(rows
            .iter()
            .any(|row| row.instance_id == guard && row.lifecycle == Lifecycle::Closed));
        assert!(rows.iter().any(|row| {
            row.session_id.as_deref() == Some(second.as_str()) && row.lifecycle == Lifecycle::Open
        }));
        session.close_coordination().await;
    }

    /// Turning coordination off replaces nothing: a committed resume or clear
    /// closes the old row and publishes no new row or owner lease, while the
    /// unchanged session keeps its row until the transition.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn registry_settings_off_prevents_resume_and_clear_incarnations() {
        use deepseek_code_core::services::local_coordination::Lifecycle;

        let dir = tempfile::tempdir().unwrap();
        let (paths, cli, root) = lc_fixture(dir.path(), true);
        let mut ids = Vec::new();
        let store = SessionStore::new(paths.open_database().unwrap());
        for name in ["first", "second", "third"] {
            let workspace = dir.path().join(name);
            std::fs::create_dir_all(&workspace).unwrap();
            ids.push(store.create(&workspace, "fixture", "fixture").unwrap());
        }
        let (first, second, third) = (&ids[0], &ids[1], &ids[2]);

        let mut session = lc_open(&cli, &paths, first, dir.path()).await;
        let guard = session
            .coordination
            .as_ref()
            .unwrap()
            .instance_id()
            .to_owned();
        // Disabling settings must not take down the running incarnation.
        lc_set_enabled(&paths, false);
        assert!(lc_rows(&root)
            .iter()
            .any(|row| row.instance_id == guard && row.lifecycle == Lifecycle::Open));
        let owners = lc_owner_files(&root);

        session.resume_saved(&paths, second).await.unwrap();
        assert_eq!(&session.id, second);
        assert!(session.coordination.is_none(), "no incarnation while off");
        let rows = lc_rows(&root);
        assert!(rows
            .iter()
            .any(|row| row.instance_id == guard && row.lifecycle == Lifecycle::Closed));
        assert!(
            !rows
                .iter()
                .any(|row| row.session_id.as_deref() == Some(second.as_str())),
            "no row for the off transition"
        );
        assert_eq!(lc_owner_files(&root), owners, "no new owner lease");

        // The positive control: re-enabling publishes the next transition.
        lc_set_enabled(&paths, true);
        session.resume_saved(&paths, third).await.unwrap();
        assert!(session.coordination.is_some(), "re-enabled transition registers");
        session.close_coordination().await;

        // The clear path behaves the same way on its own fixture.
        let clear_dir = tempfile::tempdir().unwrap();
        let (clear_paths, clear_cli, clear_root) = lc_fixture(clear_dir.path(), true);
        let workspace = clear_dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let id = SessionStore::new(clear_paths.open_database().unwrap())
            .create(&workspace, "fixture", "fixture")
            .unwrap();
        let mut cleared = lc_open(&clear_cli, &clear_paths, &id, clear_dir.path()).await;
        let clear_guard = cleared
            .coordination
            .as_ref()
            .unwrap()
            .instance_id()
            .to_owned();
        lc_set_enabled(&clear_paths, false);
        let clear_owners = lc_owner_files(&clear_root);
        let new_id = cleared.clear().await.unwrap();
        assert_ne!(new_id, id);
        assert!(cleared.coordination.is_none(), "no incarnation while off");
        assert_eq!(cleared.id, new_id);
        let rows = lc_rows(&clear_root);
        assert!(rows
            .iter()
            .any(|row| row.instance_id == clear_guard && row.lifecycle == Lifecycle::Closed));
        assert!(
            !rows
                .iter()
                .any(|row| row.session_id.as_deref() == Some(new_id.as_str())),
            "no row for the cleared conversation"
        );
        assert_eq!(lc_owner_files(&clear_root), clear_owners);
    }
}

#[cfg(test)]
mod missing_workspace_tests {
    use super::*;

    fn fixture_selection() -> Selection {
        Selection {
            providers: vec![serde_json::from_value(json!({
                "id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1",
                "api_key":"unused","api_format":"openai","enabled":true,
                "models":[{"id":"fixture","name":"Fixture","enabled":true,
                    "supports_vision":false,"supports_web_search":false}]
            }))
            .unwrap()],
            provider_id: "fixture".into(),
            model: "fixture".into(),
        }
    }

    fn fixture_cli() -> Cli {
        Cli::try_parse_with_mode_source(["dcl", "--permission-mode", "ask"]).unwrap()
    }

    struct Fixture {
        root: tempfile::TempDir,
        paths: RuntimePaths,
        first: String,
        second: String,
        session: Session,
    }

    async fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let first_id = store.create(&first, "fixture", "fixture").unwrap();
        let second_id = store.create(&second, "fixture", "fixture").unwrap();
        store.append(&second_id, "user", "history that must survive").unwrap();
        let session = Session::open(&fixture_cli(), &paths, fixture_selection(), Some(&first_id))
            .await
            .unwrap();
        Fixture {
            root,
            paths,
            first: first_id,
            second: second_id,
            session,
        }
    }

    #[tokio::test]
    async fn missing_directory_resumes_read_only_then_restores_writable_mode() {
        let mut fixture = fixture().await;
        // The first valid session owns lifecycle hooks. Missing-directory
        // admission must suspend them without forgetting that ownership.
        fixture.session.host_lifecycle_owned = true;
        fixture.session.lifecycle_owned = true;
        let second_path = fixture.root.path().join("second");
        std::fs::remove_dir_all(&second_path).unwrap();
        let before = fixture
            .session
            .store
            .db
            .conversation_metadata(&fixture.second)
            .unwrap()
            .unwrap();

        fixture
            .session
            .resume_saved(&fixture.paths, &fixture.second)
            .await
            .unwrap();
        assert!(fixture.session.is_missing_workspace());
        assert!(!fixture.session.lifecycle_owned);
        assert!(fixture.session.host_lifecycle_owned);
        let missing = fixture.session.missing_workspace().unwrap();
        assert!(missing.path.ends_with("second"));
        assert!(missing.missing_path.ends_with("second"));
        assert!(missing.reason.contains("Directory no longer exists"));
        assert_eq!(fixture.session.permission_mode(), "read-only");
        assert_eq!(fixture.session.workspace, missing.path);
        assert_eq!(
            fixture.session.store.history(&fixture.second).unwrap()[0]["content"],
            "history that must survive"
        );
        assert!(fixture
            .session
            .ensure_writable_workspace("test mutation")
            .is_err());
        assert!(fixture.session.clear().await.is_err());
        assert!(fixture
            .session
            .branch_saved(&fixture.paths, "branch")
            .await
            .is_err());
        assert!(fixture.session.set_permission_mode("ask").await.is_err());
        assert!(fixture.session.cycle_permission_mode().await.is_err());
        assert!(fixture.session.start_hooks("resume").await.is_err());
        assert!(fixture
            .session
            .wake_hooks(&fixture_cli(), &mut None)
            .await
            .is_err());
        assert!(fixture
            .session
            .turn_initial_hook(&fixture_cli(), "hook", &mut None, false)
            .await
            .is_err());
        assert!(fixture.session.sync_workspace().is_ok());
        assert!(fixture
            .session
            .store
            .db
            .resume_code(&fixture.second)
            .is_err());
        let session_memory = fixture.session.selected_session().unwrap().memory_directory();
        assert!(!session_memory.exists());
        // Read-only admission never writes the target's permission mode.
        assert_eq!(
            deepseek_code_core::services::session_permission_mode::load(
                &fixture.session.store.db,
                &fixture.second
            )
            .unwrap(),
            None
        );
        let after = fixture
            .session
            .store
            .db
            .conversation_metadata(&fixture.second)
            .unwrap()
            .unwrap();
        assert_eq!(after.updated_at, before.updated_at);
        assert_eq!(after.message_count, before.message_count);

        // Recreating the directory makes the same resume writable again.
        std::fs::create_dir_all(&second_path).unwrap();
        fixture
            .session
            .resume_saved(&fixture.paths, &fixture.second)
            .await
            .unwrap();
        assert!(!fixture.session.is_missing_workspace());
        assert_eq!(fixture.session.id, fixture.second);
        assert_eq!(
            fixture.session.workspace.canonicalize().unwrap(),
            second_path.canonicalize().unwrap()
        );
        assert_ne!(fixture.session.permission_mode(), "read-only");
        assert_eq!(std::fs::read(session_memory.join("MEMORY.md")).unwrap(), b"");
        assert!(fixture.session.lifecycle_owned);
        assert!(fixture.session.set_permission_mode("ask").await.is_ok());

        // A later switch back to the first session stays writable too.
        fixture
            .session
            .resume_saved(&fixture.paths, &fixture.first)
            .await
            .unwrap();
        assert!(!fixture.session.is_missing_workspace());
        assert_eq!(fixture.session.id, fixture.first);
        fixture.session.close().await.unwrap();
    }

    #[tokio::test]
    async fn interactive_startup_opens_a_missing_directory_while_strict_open_fails() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let project = root.path().join("gone");
        std::fs::create_dir(&project).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let id = store.create(&project, "fixture", "fixture").unwrap();
        store.append(&id, "user", "saved history").unwrap();
        std::fs::remove_dir_all(&project).unwrap();

        assert!(Session::open(
            &fixture_cli(),
            &paths,
            fixture_selection(),
            Some(&id)
        )
        .await
        .is_err());
        let session = Session::open_interactive(
            &fixture_cli(),
            &paths,
            fixture_selection(),
            Some(&id),
        )
        .await
        .unwrap();
        assert!(session.is_missing_workspace());
        assert_eq!(session.id, id);
        assert_eq!(
            session.store.history(&id).unwrap()[0]["content"],
            "saved history"
        );
        assert_eq!(session.permission_mode(), "read-only");
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn missing_directory_opens_when_its_saved_provider_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let first_id = store.create(&first, "fixture", "fixture").unwrap();
        let second_id = store.create(&second, "deleted", "deleted").unwrap();
        store.append(&second_id, "user", "keep me").unwrap();
        let mut session = Session::open(
            &fixture_cli(),
            &paths,
            fixture_selection(),
            Some(&first_id),
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&second).unwrap();

        session.resume_saved(&paths, &second_id).await.unwrap();
        assert!(session.is_missing_workspace());
        let state = session.binding_state();
        assert_eq!(state.provider_id, "deleted");
        assert_eq!(state.model, "deleted");
        assert!(state.observation_only);
        assert!(session.ensure_writable_workspace("turn").is_err());
        assert!(session.turn(
            &fixture_cli(),
            "hello",
            &mut None,
            TurnOrigin::User("hello")
        )
        .await
        .is_err());
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn status_and_model_labels_render_missing_directories() {
        let mut fixture = fixture().await;
        std::fs::remove_dir_all(fixture.root.path().join("second")).unwrap();
        fixture
            .session
            .resume_saved(&fixture.paths, &fixture.second)
            .await
            .unwrap();
        let label = crate::session_commands::model_label(&fixture.session).await;
        assert!(label.contains("read-only (directory missing)"), "{label}");
        let status = crate::status_commands::text(&fixture.session, "")
            .await
            .unwrap();
        assert!(status.contains("missing"), "{status}");
        assert!(status.contains("read-only"), "{status}");
        assert!(!status.contains("Language servers"), "{status}");
        let payload = crate::statusline_commands::payload(&fixture.session)
            .await
            .unwrap();
        assert_eq!(payload["model"]["id"], "fixture");
        assert_eq!(
            payload["cwd"],
            fixture.session.workspace.to_string_lossy().as_ref()
        );
        assert!(crate::repl::transcript(&fixture.session).is_ok());
        fixture.session.close().await.unwrap();
    }

    #[test]
    fn read_only_command_allowlist_blocks_mutation_and_turns() {
        for (command, argument) in [
            ("/resume", ""),
            ("/resume", "id"),
            ("/history", ""),
            ("/export", "file.txt"),
            ("/copy", ""),
            ("/copy-session-id", ""),
            ("/context", ""),
            ("/cost", ""),
            ("/status", ""),
            ("/sessions", ""),
            ("/help", ""),
            ("/vim", ""),
            ("/scroll-speed", "5"),
            ("/agents", ""),
            ("/subagents", ""),
            ("/exit", ""),
            ("/quit", ""),
            ("/theme", ""),
            ("/color", ""),
            ("/output-style", ""),
            ("/tasks", ""),
            ("/tasks", "list"),
            ("/tasks", "running"),
            ("/tasks", "show task-1"),
            ("/tasks", "sessions"),
            ("/tasks", "records"),
        ] {
            assert!(
                allowed_in_missing_workspace_readonly(command, argument),
                "{command} {argument}"
            );
        }
        for (command, argument) in [
            ("/clear", ""),
            ("/branch", "x"),
            ("/fork", ""),
            ("/continue", ""),
            ("/btw", "hi"),
            ("/compact", ""),
            ("/plan", ""),
            ("/goal", "do work"),
            ("/loop", "5m hi"),
            ("/model", "other"),
            ("/effort", "high"),
            ("/role", "router"),
            ("/rename", "x"),
            ("/permissions", ""),
            ("/remote-control", "listen"),
            ("/restart", ""),
            ("/add-dir", "/tmp"),
            ("/memory", ""),
            ("/lsp", ""),
            ("/mcp", ""),
            ("/agent", ""),
            ("/agents", "model general other"),
            ("/subagents", "message other hey"),
            ("/skills", ""),
            ("/plugins", ""),
            ("/tools", ""),
            ("/design", ""),
            ("/worktree", ""),
            ("/batch", ""),
            ("/workflows", ""),
            ("/rewind", ""),
            ("/subtask", ""),
            ("/background", ""),
            ("/config", ""),
            ("/settings", ""),
            ("/search-config", ""),
            ("/stats", ""),
            ("/theme", "dark"),
            ("/color", "red"),
            ("/output-style", "learning"),
            ("/tasks", "records legacy"),
            ("/tasks", "cancel task-1"),
            ("/tasks", "answer task-1 req yes"),
            ("/tasks", "stop-session id"),
            ("/tasks", "attach task-1"),
            ("/mcp__server__tool", ""),
            ("/not-a-command", ""),
            ("/exit", "now"),
            ("/quit", "now"),
        ] {
            assert!(
                !allowed_in_missing_workspace_readonly(command, argument),
                "{command} {argument}"
            );
        }
        assert_eq!(
            missing_workspace_rejected_action("/multiline"),
            Some("`/multiline`".into())
        );
        assert_eq!(
            missing_workspace_rejected_action("foo\\"),
            Some("the prompt".into())
        );
        assert_eq!(
            missing_workspace_rejected_action("/history"),
            None
        );
        assert_eq!(
            missing_workspace_rejected_action("/clear"),
            Some("`/clear`".into())
        );
        assert_eq!(
            missing_workspace_rejected_action("hello there"),
            Some("the prompt".into())
        );
        assert_eq!(
            missing_workspace_rejected_action("!ls"),
            Some("shell commands".into())
        );
        assert_eq!(
            missing_workspace_rejected_action("# remember this"),
            Some("memory notes".into())
        );
        assert_eq!(missing_workspace_rejected_action("exit"), None);
        assert_eq!(missing_workspace_rejected_action("status"), None);
        assert_eq!(
            missing_workspace_rejected_action("exit now"),
            Some("the prompt".into())
        );
    }

    #[test]
    fn read_only_footer_label_is_clean() {
        let (label, _) = crate::terminal::style::mode_indicator("read-only").unwrap();
        assert!(label.contains("read-only"), "{label}");
        assert!(label.contains("directory missing"), "{label}");
        assert!(!label.contains("shift+tab"), "{label}");
        assert_eq!(
            crate::terminal::style::status_mode("read-only"),
            "read-only \u{b7} directory missing"
        );
    }

    fn write_providers(paths: &RuntimePaths, body: &str) {
        let path = paths.layout().config_file("providers.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn fixture_providers(enabled: bool) -> String {
        format!(
            r#"[{{"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":{enabled},"models":[{{"id":"fixture","name":"Fixture","enabled":{enabled},"supports_vision":false,"supports_web_search":false}}]}}]"#
        )
    }

    #[tokio::test]
    async fn recreating_a_directory_never_promotes_a_deleted_display_provider() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        write_providers(&paths, &fixture_providers(true));
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let first_id = store.create(&first, "fixture", "fixture").unwrap();
        let second_id = store.create(&second, "deleted", "deleted").unwrap();
        let mut session = Session::open(
            &fixture_cli(),
            &paths,
            fixture_selection(),
            Some(&first_id),
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&second).unwrap();

        session.resume_saved(&paths, &second_id).await.unwrap();
        assert!(session.is_missing_workspace());
        assert!(session.binding_state().observation_only);
        let placeholder = session
            .binding_state()
            .providers
            .iter()
            .find(|provider| provider.id == "deleted")
            .expect("display placeholder")
            .clone();
        assert!(placeholder.base_url.is_empty());
        assert!(placeholder.api_key.is_empty());

        // Recreating the folder must not promote the empty-URL placeholder.
        std::fs::create_dir(&second).unwrap();
        let error = session
            .resume_saved(&paths, &second_id)
            .await
            .err()
            .expect("deleted provider must stay unavailable");
        assert!(
            format!("{error:#}").contains("Saved provider/model is unavailable"),
            "{error:#}"
        );
        assert!(session.is_missing_workspace());
        assert_eq!(session.id, second_id);
        assert!(session.binding_state().observation_only);
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn recreating_a_directory_never_promotes_a_force_enabled_display_provider() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        write_providers(&paths, &fixture_providers(false));
        let first = root.path().join("first");
        let second = root.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let first_id = store.create(&first, "fixture", "fixture").unwrap();
        let second_id = store.create(&second, "fixture", "fixture").unwrap();
        let mut session = Session::open(
            &fixture_cli(),
            &paths,
            fixture_selection(),
            Some(&first_id),
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(&second).unwrap();

        session.resume_saved(&paths, &second_id).await.unwrap();
        assert!(session.is_missing_workspace());
        let display = session.binding_state();
        assert!(display.observation_only);
        let provider = display
            .providers
            .iter()
            .find(|provider| provider.id == "fixture")
            .expect("display provider");
        assert!(provider.enabled, "display mode force-enables the provider");
        assert!(
            provider.models.iter().any(|model| model.id == "fixture" && model.enabled),
            "display mode force-enables the model"
        );

        std::fs::create_dir(&second).unwrap();
        let error = session
            .resume_saved(&paths, &second_id)
            .await
            .err()
            .expect("disabled provider must stay unavailable");
        assert!(
            format!("{error:#}").contains("Saved provider/model is unavailable"),
            "{error:#}"
        );
        assert!(session.is_missing_workspace());
        assert_eq!(session.id, second_id);
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn direct_missing_start_remembers_lifecycle_for_a_later_resume() {
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path().join("data")).unwrap();
        let project = root.path().join("gone");
        std::fs::create_dir(&project).unwrap();
        let store = SessionStore::new(paths.open_database().unwrap());
        let id = store.create(&project, "fixture", "fixture").unwrap();
        std::fs::remove_dir_all(&project).unwrap();

        let mut session = Session::open_interactive(
            &fixture_cli(),
            &paths,
            fixture_selection(),
            Some(&id),
        )
        .await
        .unwrap();
        assert!(session.is_missing_workspace());
        assert!(!session.lifecycle_owned);
        session.remember_lifecycle_host();
        assert!(session.host_lifecycle_owned);
        assert!(!session.lifecycle_owned, "no hook runs against a missing folder");

        std::fs::create_dir(&project).unwrap();
        session.resume_saved(&paths, &id).await.unwrap();
        assert!(!session.is_missing_workspace());
        assert!(session.lifecycle_owned);
        session.close().await.unwrap();
    }

    #[tokio::test]
    async fn missing_folder_notice_names_the_missing_path_without_duplicating_the_banner() {
        let mut fixture = fixture().await;
        let recorded = fixture.root.path().join("primary");
        let gone = fixture.root.path().join("gone");
        fixture.session.missing_workspace = Some(MissingWorkspace {
            path: recorded.clone(),
            missing_path: gone.clone(),
            reason: format!("Project folder no longer exists: {}", gone.display()),
        });
        let notice = fixture.session.missing_workspace_notice("the prompt");
        assert!(notice.contains(&gone.to_string_lossy().to_string()), "{notice}");
        assert!(
            !notice.contains(&recorded.to_string_lossy().to_string()),
            "{notice}"
        );
        let banner = fixture
            .session
            .missing_workspace_banner_notice()
            .expect("banner");
        assert_eq!(
            banner.to_lowercase().matches("directory no longer exists").count(),
            1,
            "{banner}"
        );
        assert!(banner.contains(&gone.to_string_lossy().to_string()), "{banner}");
        assert!(banner.contains("Project folder no longer exists"), "{banner}");

        // A plain missing directory keeps its single reason.
        fixture.session.missing_workspace = Some(MissingWorkspace {
            path: gone.clone(),
            missing_path: gone.clone(),
            reason: format!("Directory no longer exists: {}", gone.display()),
        });
        let banner = fixture
            .session
            .missing_workspace_banner_notice()
            .expect("banner");
        assert_eq!(
            banner.to_lowercase().matches("directory no longer exists").count(),
            1,
            "{banner}"
        );
        assert!(!banner.contains("Project folder"), "{banner}");
        fixture.session.missing_workspace = None;
        fixture.session.close().await.unwrap();
    }
}

#[cfg(test)]
mod compaction_cancellation_tests {
    #[test]
    fn automatic_cancellation_is_distinct_from_provider_and_hook_failures() {
        for message in [
            "Autocompact interrupted; original transcript retained",
            "Autocompact task cancelled; original transcript retained",
            "Interrupted",
            "Interrupted: automatic compaction cancelled before it was saved",
            "Interrupted: automatic compaction cancelled after commit",
            "Interrupted by SDK host (session fixture)",
        ] {
            assert!(
                super::is_turn_cancel_error(&anyhow::anyhow!(message)),
                "{message}"
            );
        }
        for message in [
            "Provider request failed",
            "Hook failed",
            "Hook failed: cancel requested",
            "Autocompact task cancelled unexpectedly by provider",
            "SDK turn interrupted unexpectedly by provider",
        ] {
            assert!(
                !super::is_turn_cancel_error(&anyhow::anyhow!(message)),
                "{message}"
            );
        }
    }

    #[test]
    fn context_reset_and_compaction_notice_serialize_distinct_reasons() {
        use deepseek_code_core::native_engine::tool_loop::{ContextResetReason, EngineEvent};
        let plan = super::event_json(&EngineEvent::ContextReset {
            session_id: "s1".into(),
            boundary_id: "b1".into(),
            assistant_id: Some("a2".into()),
            reason: ContextResetReason::PlanApproval,
        })
        .unwrap();
        assert_eq!(plan["type"], "context_reset");
        assert_eq!(plan["reason"], "plan_approval");

        let auto = super::event_json(&EngineEvent::ContextReset {
            session_id: "s1".into(),
            boundary_id: "b2".into(),
            assistant_id: Some("a3".into()),
            reason: ContextResetReason::AutoCompact,
        })
        .unwrap();
        assert_eq!(auto["type"], "context_reset");
        assert_eq!(auto["reason"], "auto_compact");

        let notice = super::event_json(&EngineEvent::CompactionNotice(
            "Auto-compacting conversation…".into(),
        ))
        .unwrap();
        assert_eq!(notice["type"], "compaction_notice");
        assert_eq!(notice["message"], "Auto-compacting conversation…");
    }

    #[test]
    fn ocr_progress_serializes_every_field() {
        use deepseek_code_core::native_engine::tool_loop::{EngineEvent, OcrProgressEvent};
        let progress = OcrProgressEvent {
            phase: "ocr_tool".into(),
            stage: "recognizing".into(),
            current: 2,
            total: 5,
            page: Some(1),
            backend: Some("cpu".into()),
            message: "Local OCR: recognizing text 2/5".into(),
            done: false,
        };
        let value = super::event_json(&EngineEvent::OcrProgress(progress)).unwrap();
        assert_eq!(value["type"], "ocr_progress");
        assert_eq!(value["phase"], "ocr_tool");
        assert_eq!(value["stage"], "recognizing");
        assert_eq!(value["current"], 2);
        assert_eq!(value["total"], 5);
        assert_eq!(value["page"], 1);
        assert_eq!(value["backend"], "cpu");
        assert_eq!(value["message"], "Local OCR: recognizing text 2/5");
        assert_eq!(value["done"], false);

        let done = OcrProgressEvent::finished("auto_image", "Local OCR finished");
        let value = super::event_json(&EngineEvent::OcrProgress(done)).unwrap();
        assert_eq!(value["type"], "ocr_progress");
        assert_eq!(value["phase"], "auto_image");
        assert_eq!(value["stage"], "done");
        assert_eq!(value["done"], true);
        assert_eq!(value["page"], serde_json::Value::Null);
        assert_eq!(value["backend"], serde_json::Value::Null);
    }

    #[test]
    fn resource_alerts_serialize_kind_summary_and_details() {
        use deepseek_code_core::native_engine::tool_loop::EngineEvent;
        use deepseek_code_core::services::resource_monitor::{
            ResourceAlert, ResourceKey, ResourceKind,
        };
        for (key, kind, name) in [
            (ResourceKey::Cpu, ResourceKind::Cpu, "cpu"),
            (ResourceKey::Memory, ResourceKind::Memory, "memory"),
            (
                ResourceKey::Disk("workspace, data".into()),
                ResourceKind::Disk,
                "disk",
            ),
        ] {
            let alert = ResourceAlert {
                key,
                kind,
                summary: "Low memory: 1.0 GiB available".into(),
                details: "Reduce parallel jobs.".into(),
            };
            let value = super::event_json(&EngineEvent::ResourceAlert(alert)).unwrap();
            assert_eq!(value["type"], "resource_alert");
            assert_eq!(value["kind"], name);
            assert_eq!(value["summary"], "Low memory: 1.0 GiB available");
            assert_eq!(value["details"], "Reduce parallel jobs.");
        }
    }
}

#[cfg(test)]
mod recovery_result_tests {
    use super::*;
    #[test]
    fn final_reply_skips_narration_before_the_last_tool_call() {
        let text = "I'll look first.\n\nThe answer.";
        assert_eq!(final_reply(text, "I'll look first.".len()), "The answer.");
        // A turn that ends right after a tool keeps the whole text.
        assert_eq!(final_reply(text, text.len()), text);
        assert_eq!(final_reply("", 0), "");
    }

    #[test]
    fn recovery_result_keeps_reported_statistics_and_denials_without_summing_session_cost() {
        let previous = json!({"usage":{"input_tokens":17,"output_tokens":3,"details":{"cached_tokens":4}},
            "num_turns":2,"permission_denials":[{"tool_name":"Bash","tool_use_id":"first"}],"total_cost_usd":5});
        let next = json!({"usage":{"input_tokens":11,"output_tokens":null},"num_turns":1,
            "permission_denials":[{"tool_name":"Edit","tool_use_id":"second"}],"total_cost_usd":7});
        let payload = complete_sdk_result(
            Some(merge_attempt_results(Some(previous.clone()), Some(next))),
            7.0,
        );
        assert_eq!(payload["num_turns"], 3);
        assert_eq!(payload["permission_denials"].as_array().unwrap().len(), 2);
        assert_eq!(payload["total_cost_usd"], 7.0);
        let failed = complete_sdk_result(Some(previous), 5.0);
        assert_eq!(failed["usage"], json!({}));
        assert_eq!(payload["usage"], json!({}));
        for key in [
            "usage",
            "num_turns",
            "total_cost_usd",
            "permission_denials",
            "structured_output",
            "stop_reason",
        ] {
            assert!(failed.get(key).is_some());
            assert!(complete_sdk_result(None, 0.0).get(key).is_some());
        }
        assert_eq!(complete_sdk_result(None, 0.0)["usage"], json!({}));
    }
}

#[cfg(test)]
mod request_usage_tests {
    use super::*;
    #[tokio::test]
    async fn read_only_shutdown_leaves_jobs_worker_and_shared_hooks_untouched() {
        use clap::Parser;
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(directory.path().join("data")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let provider = serde_json::from_value(json!({"id":"fixture","name":"Fixture","base_url":"http://127.0.0.1:1","api_key":"unused","api_format":"openai","enabled":true,"models":[{"id":"fixture-model","name":"Fixture","enabled":true,"supports_vision":false,"supports_web_search":false}]})).unwrap();
        let selection = Selection {
            providers: vec![provider],
            provider_id: "fixture".into(),
            model: "fixture-model".into(),
        };
        let cli = Cli::parse_from(["dcl"]);
        let mut session = Session::open(&cli, &paths, selection, None).await.unwrap();
        let id = session.id.clone();
        let now = chrono::Utc::now().timestamp_millis() as u64;
        let current = std::process::id();

        // A managed task that a real `/exit` would cancel.
        let job_id = uuid::Uuid::new_v4().to_string();
        let job_dir = paths.data_dir.join("tasks/background").join(&job_id);
        std::fs::create_dir_all(&job_dir).unwrap();
        let job = deepseek_code_core::services::background_sessions::Job {
            id: job_id.clone(),
            foreground: false,
            parent_session_id: id.clone(),
            session_id: id.clone(),
            title: "running task".into(),
            status: "running".into(),
            supervisor_pid: Some(current),
            child_pid: Some(current),
            started_ms: now,
            heartbeat_ms: now,
            finished_ms: None,
            exit_code: None,
            error: None,
            launched: true,
        };
        std::fs::write(job_dir.join("state.json"), serde_json::to_vec(&job).unwrap()).unwrap();

        // A live persistent worker that a real `/exit` would shut down.
        let worker_id = uuid::Uuid::new_v4().to_string();
        let worker_dir = paths
            .data_dir
            .join("state/workers")
            .join(&id)
            .join(&worker_id);
        std::fs::create_dir_all(&worker_dir).unwrap();
        let worker = deepseek_code_core::services::session_worker::Worker {
            id: worker_id.clone(),
            session_id: id.clone(),
            root: paths.data_dir.clone(),
            workspace: session.workspace.clone(),
            executable: std::env::current_exe().unwrap(),
            endpoint: "unused".into(),
            status: "running".into(),
            supervisor_pid: Some(current),
            child_pid: Some(current),
            heartbeat_ms: now,
            active_job: Some(job_id.clone()),
            error: None,
        };
        std::fs::write(
            worker_dir.join("worker.json"),
            serde_json::to_vec(&worker).unwrap(),
        )
        .unwrap();
        std::fs::write(
            paths.data_dir.join("state/workers").join(&id).join("current.json"),
            serde_json::to_vec(&worker_id).unwrap(),
        )
        .unwrap();

        // A shared asynchronous hook owned by the other process.
        let digest = ring::digest::digest(&ring::digest::SHA256, id.as_bytes());
        let key: String = digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
        let hook_task = deepseek_code_core::data_layout::DataLayout::from_root(&paths.data_dir).state_dir("hook-async").join(key).join("task");
        std::fs::create_dir_all(&hook_task).unwrap();
        std::fs::write(hook_task.join("owner"), "").unwrap();

        // The other process owns the execution lease throughout.
        let owner = session.store.db.open_session(&id).unwrap().acquire_execution().unwrap();
        session.close_owned_local().await.unwrap();

        assert!(
            session.store.db.execution_active_for(&id).unwrap(),
            "the other owner keeps the lease"
        );
        assert_eq!(
            deepseek_code_core::services::background_sessions::get(&paths.data_dir, &job_id)
                .unwrap()
                .status,
            "running"
        );
        assert!(!job_dir.join("cancel").exists(), "the job was not cancelled");
        assert_eq!(
            deepseek_code_core::services::session_worker::current(&paths.data_dir, &id)
                .unwrap()
                .unwrap()
                .status,
            "running",
            "the worker was not stopped"
        );
        assert!(
            !hook_task.join("cancel").exists(),
            "a local shutdown must not cancel shared hooks"
        );

        // An ordinary close still signals the shared hook once the owner is gone.
        drop(owner);
        session.close().await.unwrap();
        assert!(hook_task.join("cancel").exists());
    }
}

#[cfg(test)]
#[path = "session_binding_tests.rs"]
mod binding_tests;
#[cfg(test)]
#[path = "startup_contention_tests.rs"]
mod startup_contention_tests;

#[cfg(test)]
#[path = "session_origin_tests.rs"]
mod origin_tests;
