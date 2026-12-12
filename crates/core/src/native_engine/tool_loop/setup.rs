//! Construction and host configuration of the executor.
use super::*;

impl ToolLoopExecutor {
    pub fn with_response_schema(mut self, schema: Option<Value>) -> Result<Self> {
        if let Some(schema) = &schema {
            crate::structured_output::validate_schema(schema)?;
        }
        self.openai_client = self.openai_client.with_response_schema(schema.clone());
        self.anthropic_client = self.anthropic_client.with_response_schema(schema.clone());
        self.response_schema = schema;
        Ok(self)
    }

    pub fn with_max_turns(mut self, max_turns: Option<u32>) -> Result<Self> {
        if let Some(max_turns) = max_turns {
            anyhow::ensure!(max_turns > 0, "max_turns must be greater than zero");
            self.max_tool_iterations = Some(max_turns as usize);
        }
        Ok(self)
    }

    pub fn new(
        provider: ResolvedProvider,
        messages: Vec<Value>,
        system_prompt: Option<String>,
        max_tokens: u32,
        event_tx: mpsc::Sender<EngineEvent>,
        workspace_cwd: String,
        reasoning_mode: ReasoningMode,
    ) -> Self {
        let protected_input = messages.iter().rposition(|m| m["origin"] == "typed");
        Self {
            auto_manual_interactive: false,
            permission_host_available: true,
            mode_override: None,
            toolscript_approval: None,
            approval_origin: None,
            toolscript_hosts: Vec::new(),
            local_goal_frontend: false,
            context_usage: None,
            compaction_queued: false,
            suggestion: None,
            auto_history: messages.clone(),
            projected_results: Default::default(),
            model_selector: provider.model.id.clone(),
            provider,
            messages,
            context_boundary_id: None,
            applied_compaction: false,
            shell_cwd_needs_report: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            shell_redundant_cd: Arc::default(),
            bash_coaching: BashCoachingState::default(),
            todo_reminder: TodoReminderState::default(),
            shell_cwd_batch: Arc::new(std::sync::Mutex::new(None)),
            system_prompt,
            file_editing_slot: None,
            deep_confirmation_rule: None,
            max_tokens,
            max_tool_iterations: crate::config::OrchestrationConfig::max_tool_iterations(),
            response_schema: None,
            event_tx,
            anthropic_client: AnthropicClient::new(),
            openai_client: OpenAIClient::new(),
            workspace_cwd,
            fallback_cwd: None,
            mcp_registry: None,
            mcp_outputs: HashMap::new(),
            file_state: Default::default(),
            mcp_tools: Vec::new(),
            mcp_read_only_tools: std::collections::HashSet::new(),
            mcp_states: Default::default(),
            mcp_generation: 0,
            streaming_tool_args: HashMap::new(),
            conv_id: None,
            prompt_cache_scope: None,
            parent_message_id: None,
            executor_history: None,
            answer_waiters: Arc::new(Mutex::new(HashMap::new())),
            permission_mailbox: Default::default(),
            permission_interrupted: Arc::new(std::sync::Mutex::new(None)),
            approval_notes: Arc::new(std::sync::Mutex::new(Vec::new())),
            pending_tool_load_reminders: Vec::new(),
            approved_call: None,
            runtime_agents: Default::default(),
            provider_manager: None,
            permission_manager: None,
            file_memory: None,
            browser: None,
            edit_tool_profile: crate::services::customization::EditToolProfile::Legacy,
            prompt_profile: PromptProfile::Desktop,
            context_reminders: Vec::new(),
            session_system_rules: String::new(),
            session_reminders: Default::default(),
            knowledge_hints: None,
            replay_project_index: None,
            in_flight_window: None,
            protected_input,
            pending_inputs: Vec::new(),
            replay_tools: Vec::new(),
            replay_request_links: Default::default(),
            replay_snapshots: Vec::new(),
            tool_order: 0,
            standalone_frontend: false,
            turn_context: Vec::new(),
            reasoning_mode,
            prefetch_engine: None,
            bundled_resources: Arc::default(),
            search_config_path: None,
            allowed_tools: None,
            read_only_shell: false,
            learning_tools: None,
            delegation_depth: 0,
            owned_children: Default::default(),
            child_resumes: Arc::new(AtomicUsize::new(0)),
            subagent_hook_context: None,
            delegation_parent: None,
            observed_parent_mode: std::sync::Mutex::new(None),
            hooks: None,
            resource_monitor: None,
            stop_hook_active: false,
            stop_hook_blocks: 0,
            goal_db: None,
            skill_shell_active: false,
            raw_web_fetch: false,
            pending_user_skill: None,
            manual_skill_active: false,
            durable_user_input: false,
            turn_delivery: Default::default(),
            require_pending_peer_message: false,
            require_hook_wake: false,
            execution_lease: None,
            message_deliveries: 0,
            pending_plan_reset: None,
            added_directories: Vec::new(),
            allowed_directories: Vec::new(),
            loaded_tools: Default::default(),
            exposed_tools: None,
            builtin_names: Default::default(),
            host_tool: None,
            super_agent_role: crate::super_agent::Role::Agent,
            member_router: None,
            super_agent_member: None,
            super_agent: None,
            turn_scope: uuid::Uuid::new_v4().to_string(),
            invocation_counter: 0,
            last_reported_input_tokens: None,
            last_request_message_tokens: None,
            last_request_overhead_tokens: 0,
            auto_compaction_warned: false,
            compaction_gate: Default::default(),
            reminder_anchor: None,
        }
    }

    /// One distinct execution of a provider call. The turn scope keeps it
    /// unique across model responses, turns, compaction segments and resume.
    pub(super) fn next_invocation_id(&mut self) -> String {
        self.invocation_counter += 1;
        format!("inv-{}-{}", self.turn_scope, self.invocation_counter)
    }

    pub fn with_learning_tools(
        mut self,
        tools: Option<Arc<std::sync::Mutex<Vec<String>>>>,
    ) -> Self {
        self.learning_tools = tools;
        self
    }

    pub(in crate::native_engine) fn with_allowed_directories(mut self, directories: Vec<std::path::PathBuf>) -> Self {
        self.allowed_directories = directories;
        self
    }

    pub(in crate::native_engine) fn with_user_skill(mut self, skill: Option<Value>) -> Self {
        self.pending_user_skill = skill;
        self
    }

    pub fn with_hooks(mut self, mut hooks: crate::services::tool_hooks::HookRunner) -> Self {
        if hooks.has_hooks() {
            hooks.transcript_history = self.executor_history.clone();
            self.hooks = Some(Arc::new(hooks));
        }
        self
    }

    pub fn with_goal_state(mut self, db: Arc<crate::db::session_store::Stores>) -> Self {
        self.goal_db = Some(db);
        // Session-backed tools enter the catalog once storage is bound.
        self.builtin_names.take();
        self
    }

    pub fn with_resource_monitor(
        mut self,
        monitor: Option<crate::services::resource_monitor::ResourceMonitor>,
    ) -> Self {
        self.resource_monitor = monitor;
        self
    }

    pub(in crate::native_engine) fn with_applied_compaction(mut self, applied: bool) -> Self {
        self.applied_compaction = applied;
        if applied {
            self.shell_cwd_needs_report
                .store(true, std::sync::atomic::Ordering::Release);
            self.bash_coaching.reset();
            self.todo_reminder.reset();
        }
        self
    }

    /// Bind the supplied messages to the compaction boundary they were built
    /// from. Plan resets update the binding from their own boundary id.
    pub fn with_context_boundary(mut self, boundary: Option<String>) -> Self {
        self.context_boundary_id = boundary;
        self
    }

    /// The compact boundary this transcript starts from. Recorded with each
    /// request so a status view can prove which context it used. It comes from
    /// the same read that produced `messages`, not from the database at send
    /// time: a boundary committed after this executor was built describes a
    /// transcript these messages do not contain.
    pub(super) fn context_boundary(&self) -> Option<String> {
        self.context_boundary_id.clone()
    }

    pub fn with_bundled_resources(
        mut self,
        resources: Arc<crate::skills::bundled_resources::Resources>,
    ) -> Self {
        self.bundled_resources = resources;
        self
    }

    pub fn with_search_config_path(mut self, path: std::path::PathBuf) -> Self {
        self.search_config_path = Some(path);
        self
    }

    pub fn with_conv_id(mut self, conv_id: String) -> Self {
        if self.conv_id.as_ref().is_some_and(|id| *id != conv_id) {
            self.executor_history = None;
            self.file_state = Default::default();
        }
        self.conv_id = Some(conv_id);
        self.builtin_names.take();
        self
    }

    /// Bind the role from the already admitted history. Both the native
    /// executor and private worker keep using that same session incarnation.
    pub fn with_durable_super_agent(
        self,
        runtime: crate::super_agent::crp::ToolRuntime,
    ) -> Result<Self> {
        let role = match &self.executor_history {
            Some(history) => crate::super_agent::role::load(history, &runtime.session_id)?,
            None => crate::super_agent::role::load(&runtime.db, &runtime.session_id)?,
        };
        self.bind_super_agent(role, runtime)
    }

    pub(in crate::native_engine) fn bind_super_agent(
        mut self,
        role: crate::super_agent::Role,
        mut runtime: crate::super_agent::crp::ToolRuntime,
    ) -> Result<Self> {
        if let Some(ExecutorHistory::Session(session)) = &self.executor_history {
            anyhow::ensure!(session.id() == runtime.session_id, "Role session changed");
            runtime.db = Arc::new(session.scoped_stores());
        }
        if let Some((task, member)) =
            crate::super_agent::role::membership(&runtime.db, &runtime.session_id)?
        {
            self.member_router = Some(
                runtime
                    .db
                    .member_router(&task)
                    .context("Cannot identify current Router permission policy")?,
            );
            self.super_agent_member = Some(member);
            self.permission_manager
                .get_or_insert_with(crate::runtime::default_permissions);
        }
        self.super_agent_role = role;
        self.super_agent = Some(runtime);
        Ok(self)
    }

    pub(in crate::native_engine) fn assistant_message_id(&self) -> Option<&str> {
        self.parent_message_id.as_deref()
    }

    pub fn with_parent_message_id(mut self, message_id: String) -> Self {
        self.parent_message_id = Some(message_id);
        self
    }

    pub fn with_parent_message_id_option(mut self, message_id: Option<String>) -> Self {
        self.parent_message_id = message_id;
        self
    }

    /// Treat these built-ins as already loaded, as a resumed session or a
    /// durable job must. The loading gate is never widened beyond this set, and
    /// the given order is the order their definitions are sent in.
    pub(in crate::native_engine) fn with_loaded_tools(mut self, loaded: impl IntoIterator<Item = String>) -> Self {
        self.loaded_tools.extend(loaded);
        self
    }

    /// Records a ToolLoad result produced outside a model turn (the remote MCP
    /// host has no transcript to restore it from). Only a successful search's
    /// structured marker loads anything.
    pub(in crate::native_engine) fn record_tool_load(&mut self, output: &str) {
        let mut loaded = super::catalog::LoadedTools::default();
        Self::absorb_loaded(output, &mut loaded);
        self.loaded_tools.extend(loaded.order);
    }

    /// The tools ToolLoad has loaded on this executor, in load order.
    pub(in crate::native_engine) fn loaded_tool_names(&self) -> Vec<String> {
        self.loaded_tools.iter().cloned().collect()
    }

    /// The tool names this request actually carried, so a resident call is
    /// gated exactly as it was for the originating request.
    pub(in crate::native_engine) fn with_exposed_tools(mut self, exposed: std::collections::HashSet<String>) -> Self {
        self.exposed_tools = Some(exposed);
        self
    }

    /// A durable owner answers permission prompts through its own channel.
    pub(in crate::native_engine) fn permission_mailbox_handle(
        &self,
    ) -> crate::native_engine::permission_response::Mailbox {
        self.permission_mailbox.clone()
    }

    pub fn with_answer_waiters(
        mut self,
        waiters: Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>,
    ) -> Self {
        self.answer_waiters = waiters;
        self
    }

    pub fn get_answer_waiters(&self) -> Arc<Mutex<HashMap<String, oneshot::Sender<String>>>> {
        self.answer_waiters.clone()
    }

    pub fn with_mcp_registry(mut self, registry: Arc<McpToolRegistry>) -> Self {
        self.mcp_registry = Some(registry);
        self
    }

    pub fn with_permission_manager(mut self, manager: Arc<PermissionManager>) -> Self {
        if manager.get_mode() == crate::permissions::PermissionMode::PlanMode {
            self.system_prompt.get_or_insert_with(String::new).push_str("\nThis turn starts in plan mode. Investigate and prepare a plan before implementation. Shell commands, including builds and tests, run directly unless the shared danger filter rejects them or an explicit ask/deny rule applies. Direct project editing tools remain blocked. Save a concrete Markdown implementation and verification plan to the dedicated session plan file, then call ExitPlanMode (the legacy plan text parameter is also accepted). It requests explicit user approval of the execution mode, including a return to bypass when offered. Read, Glob and Grep may inspect files outside the project. CodeGraph initialization and index refresh may generate indexes in external reference directories using Shell; use an explicit directory in the command. MCP tools default to read-only unless their readOnlyHint explicitly says otherwise. Do not claim approval without a successful ExitPlanMode result.\n");
        }
        self.permission_manager = Some(manager);
        self
    }

    pub fn with_file_memory(mut self, memory: crate::services::memory_files::FileMemory) -> Self {
        self.replay_project_index = Some(memory.prompt_project_index());
        self.file_memory = Some(memory);
        self
    }

    pub fn with_prompt_profile(mut self, profile: PromptProfile) -> Self {
        self.prompt_profile = profile;
        self
    }

    pub(crate) fn with_session_reminders(mut self, parts: crate::prompt::SessionReminders) -> Self {
        self.set_session_reminders(parts);
        self
    }

    pub(super) fn set_session_reminders(&mut self, parts: crate::prompt::SessionReminders) {
        self.session_system_rules = parts.system_rules();
        self.session_reminders = parts.clone();
        self.standalone_frontend = parts.standalone_frontend;
        self.context_reminders = crate::prompt::first_message_reminders(parts);
    }

    pub fn with_context_reminders(mut self, reminders: Vec<String>) -> Self {
        self.context_reminders = reminders;
        self
    }

    pub fn with_turn_context(mut self, entries: Vec<crate::services::turn_context::Entry>) -> Self {
        self.turn_context = entries;
        self
    }

    pub fn with_allowed_tools(mut self, tools: Option<Vec<String>>) -> Self {
        self.allowed_tools = tools;
        self
    }

    pub fn with_read_only_shell(mut self, read_only_shell: bool) -> Self {
        self.read_only_shell = read_only_shell;
        self
    }

    pub(crate) fn with_provider_manager(
        mut self,
        manager: Option<Arc<tokio::sync::Mutex<super::super::provider_manager::ProviderManager>>>,
    ) -> Self {
        self.provider_manager = manager;
        self
    }

    pub(crate) fn with_runtime_agents(mut self, agents: super::super::runtime_agents::Catalog) -> Self {
        self.runtime_agents = agents;
        self
    }

    pub(crate) fn with_edit_tool_profile(
        mut self,
        profile: crate::services::customization::EditToolProfile,
    ) -> Self {
        self.edit_tool_profile = profile;
        self
    }

    pub(crate) fn with_browser(mut self, browser: Option<crate::tools::browser::Backend>) -> Self {
        self.browser = browser;
        self
    }

    pub fn with_prefetch_engine(mut self, engine: Arc<PrefetchEngine>) -> Self {
        self.prefetch_engine = Some(engine);
        self
    }

    /// Serve this mode's tool selection instead of the workspace's active mode.
    pub fn with_mode_override(mut self, mode: crate::modes::ModeConfig) -> Self {
        self.mode_override = Some(mode);
        self
    }

    pub fn with_permission_host(mut self, available: bool) -> Self {
        self.permission_host_available = available;
        self
    }

    pub fn with_local_goal_frontend(mut self, enabled: bool) -> Self {
        self.local_goal_frontend = enabled;
        self
    }

    pub fn with_context_usage(mut self, usage: Option<(u64, u64)>) -> Self {
        self.context_usage = usage;
        self
    }

    pub fn with_executor_history(mut self, history: ExecutorHistory) -> Result<Self> {
        anyhow::ensure!(
            self.conv_id.as_deref() == Some(history.id()),
            "Executor transcript belongs to another session"
        );
        self.file_state.session = match &history {
            ExecutorHistory::Session(s) => {
                self.file_state.views =
                    super::super::file_state::CodegraphViews::for_session(s.address());
                Some(s.clone())
            }
            ExecutorHistory::Shared(..) => None,
        };
        if let Some(hooks) = self.hooks.as_mut() {
            Arc::make_mut(hooks).transcript_history = Some(history.clone());
        }
        if let ExecutorHistory::Session(shard) = &history {
            (self.protected_input, self.pending_inputs) =
                shard.read(|r| r.protected_inputs(&self.messages))?;
        }
        self.executor_history = Some(history);
        self.builtin_names.take();
        Ok(self)
    }

    pub fn with_auto_manual_interactive(mut self, interactive: bool) -> Self {
        self.auto_manual_interactive = interactive;
        self
    }

    pub(crate) fn with_owned_children(mut self, children: delegation::OwnedChildren) -> Self {
        self.owned_children = children;
        self
    }

    pub(crate) fn with_hook_wake(mut self, required: bool) -> Self {
        self.require_hook_wake = required;
        self
    }
}
