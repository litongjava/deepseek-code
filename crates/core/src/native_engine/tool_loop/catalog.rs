//! Which tools a request offers, and how the model loads the others.
use super::*;
use crate::mcp::tool_executor::is_resource_tool;

/// Tools the model loaded with ToolLoad, in the order they were first loaded.
/// Membership is a set so a repeated load neither moves a tool nor advertises
/// it twice; iteration follows the first load, which is also the order their
/// definitions are appended to the next request.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct LoadedTools {
    pub(super) order: Vec<String>,
    pub(super) names: std::collections::BTreeSet<String>,
}

impl LoadedTools {
    pub(super) fn insert(&mut self, name: String) -> bool {
        if self.names.insert(name.clone()) {
            self.order.push(name);
            true
        } else {
            false
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, String> {
        self.order.iter()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.order.len()
    }

    pub(super) fn extend<I: IntoIterator<Item = String>>(&mut self, names: I) {
        for name in names {
            self.insert(name);
        }
    }

    pub(super) fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.order.retain(|name| keep(name));
        self.names.retain(|name| keep(name));
    }
}

// The membership set is what the loading policy consults; order never widens it.
impl std::ops::Deref for LoadedTools {
    type Target = std::collections::BTreeSet<String>;

    fn deref(&self) -> &Self::Target {
        &self.names
    }
}

/// The "agent types (subagent_type)" block under `heading`: one line per
/// built-in or custom definition plus `fork`, sorted by id. The first line of a
/// description is used, cut at 160 characters; nothing time-dependent enters the
/// text, so an unchanged set of definitions produces the same request bytes.
/// Agent carries it as "Available agent types"; while Agent is deferred,
/// ToolLoad carries it so the model can learn the types before loading it.
pub(super) fn agent_type_listing(
    definitions: &[crate::services::agents::Definition],
    heading: &str,
) -> String {
    fn one_line(description: &str) -> String {
        let first = description.lines().next().unwrap_or_default().trim();
        if first.chars().count() <= 160 {
            return first.to_owned();
        }
        let mut cut: String = first.chars().take(160).collect();
        cut.push('…');
        cut
    }
    let mut lines: std::collections::BTreeMap<String, String> = definitions
        .iter()
        .map(|definition| (definition.id.clone(), one_line(&definition.description)))
        .collect();
    // "fork" is accepted by name without a stored definition.
    lines.insert(
        "fork".into(),
        "Forks this session; the fork keeps the full history.".into(),
    );
    let mut listing = format!("\n\n{heading}");
    for (id, description) in lines {
        listing.push_str(&format!("\n- {id}: {description}"));
    }
    listing
}

/// Provider credentials are request-scoped, including parallel tool execution.
/// Every built-in tool as the Code profile presents it, for the tool settings.
pub fn builtin_tool_catalog() -> Vec<crate::tools::ToolDefinition> {
    let mut tools = get_tool_definitions();
    tools.extend(
        crate::mcp::McpToolRegistry::resource_definitions()
            .into_iter()
            .map(crate::tools::ToolDefinition::from)
            .map(|mut tool| {
                tool.summary = Some(
                    match tool.name.as_str() {
                        "ListMcpResources" => "List an MCP server's resources",
                        _ => "Read an MCP resource",
                    }
                    .to_owned(),
                );
                tool
            }),
    );
    tools.extend(delegation::definitions());
    tools.push(script_workflow::definition());
    tools = adapt_tools(tools, crate::prompt::PromptProfile::Code);
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools.dedup_by(|a, b| a.name == b.name);
    tools
}

/// The built-in catalog with the session-dependent tools included only when
/// this session can offer them. The first-message tool list uses it so it never
/// advertises a tool the executor would not load.
pub(crate) fn builtin_catalog_for_session(
    profile: crate::prompt::PromptProfile,
    session_search: bool,
    goal_proposals: bool,
    compaction_requests: bool,
    delegation: bool,
    workflow: bool,
) -> Vec<crate::tools::ToolDefinition> {
    let mut tools = get_tool_definitions();
    if !session_search {
        tools.retain(|tool| tool.name != crate::tools::context_search::NAME);
    }
    if !goal_proposals {
        tools.retain(|tool| tool.name != "ProposeGoal");
    }
    if !compaction_requests {
        tools.retain(|tool| tool.name != "CompactContext" && tool.name != "Restart");
    }
    if delegation {
        tools.extend(delegation::definitions());
    }
    if workflow {
        tools.push(script_workflow::definition());
    }
    let mut tools = adapt_tools(tools, profile);
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools.dedup_by(|a, b| a.name == b.name);
    tools
}

/// The MCP definitions discovered for this environment and the names the
/// registry marks read-only. The executor and the first-message listing share
/// it so both see the same catalog.
pub(crate) async fn discover_mcp_tools(
    registry: &crate::mcp::McpToolRegistry,
) -> Result<(
    Vec<crate::tools::ToolDefinition>,
    std::collections::HashSet<String>,
)> {
    let mut builtin = get_tool_definitions();
    builtin.extend(delegation::definitions());
    builtin.push(script_workflow::definition());
    let builtin = builtin
        .into_iter()
        .map(|tool| tool.name)
        .collect::<std::collections::HashSet<_>>();
    let discovered = registry.get_all_tools().await?;
    let read_only = discovered
        .iter()
        .filter(|tool| tool.is_read_only())
        .map(|tool| tool.name.clone())
        .collect();
    let tools = discovered
        .into_iter()
        .map(|tool| {
            anyhow::ensure!(
                !builtin.contains(&tool.name),
                "MCP tool conflicts with native tool: {}",
                tool.name
            );
            Ok(tool.into())
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((tools, read_only))
}

/// The on-demand catalog a session's first message lists: built-ins with the
/// on-demand switch first, then MCP tools whose server is on demand. Both
/// groups are sorted so a registry reordering never changes the text.
pub(crate) fn loadable_tool_lists(
    customization: &crate::services::customization::Customization,
    catalog: &[crate::tools::ToolDefinition],
    mcp_tools: &[crate::tools::ToolDefinition],
    mcp_states: &std::collections::BTreeMap<String, McpState>,
    allowed_tools: Option<&[String]>,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let allowed =
        |name: &str| allowed_tools.is_none_or(|names| names.iter().any(|granted| granted == name));
    // Without a callable loader nothing in the list could be loaded, so the
    // first message must not promise one.
    if !(customization.loading("ToolLoad").enabled && allowed("ToolLoad")) {
        return (Vec::new(), Vec::new());
    }
    let mut builtin: Vec<(String, String)> = catalog
        .iter()
        .filter(|tool| allowed(&tool.name))
        .filter(|tool| {
            let loading = customization.loading(&tool.name);
            loading.on_demand && !loading.enabled
        })
        .map(|tool| {
            (
                tool.name.clone(),
                customization.listing_text(tool).to_owned(),
            )
        })
        .collect();
    let mut mcp: Vec<(String, String)> = mcp_tools
        .iter()
        .filter(|tool| allowed(&tool.name) && !customization.is_disabled(&tool.name))
        .filter(|tool| {
            crate::mcp::states::server_of(&tool.name).is_some_and(|server| {
                crate::mcp::states::effective(mcp_states, server) == McpState::OnDemand
            })
        })
        .map(|tool| {
            (
                tool.name.clone(),
                customization.listing_text(tool).to_owned(),
            )
        })
        .collect();
    let by_name = |a: &(String, String), b: &(String, String)| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    };
    builtin.sort_by(by_name);
    mcp.sort_by(by_name);
    (builtin, mcp)
}

impl ToolLoopExecutor {
    /// A successful ToolLoad keeps a tool loaded for the rest of the session.
    /// Only the result of an actual assistant ToolLoad call counts, when that
    /// result belongs to that same call: one ordered pass binds each call id
    /// once, so a prompt, a summary, a non-assistant tool_use, an orphan
    /// result, a result before its call, a repeated call id or a second result
    /// for one id can never grant a tool.
    pub(super) fn restore_loaded_tools(&mut self) {
        /// Where one call id stands while the history is read in order.
        #[derive(Clone, Copy)]
        enum Call {
            /// Registered by an assistant call, waiting for its own result.
            /// The flag is whether that call was ToolLoad.
            Pending(bool),
            /// Its result was already read, so the id may not come back.
            Consumed,
            /// The id was registered twice, so nothing about it is trusted.
            Conflict,
        }
        // A repeated call id would let a later name take over the earlier
        // call's result, and a consumed id would let an old failure be replayed
        // as a success. Both are recorded instead of overwritten.
        fn register(calls: &mut HashMap<String, Call>, id: &str, is_search: bool) {
            let state = match calls.get(id) {
                None => Call::Pending(is_search),
                Some(_) => Call::Conflict,
            };
            calls.insert(id.to_owned(), state);
        }
        /// Takes the call this result answers, once. `None` means the result is
        /// orphaned, already used or ambiguous.
        fn take(calls: &mut HashMap<String, Call>, id: &str) -> Option<bool> {
            let Call::Pending(is_search) = *calls.get(id)? else {
                return None;
            };
            calls.insert(id.to_owned(), Call::Consumed);
            Some(is_search)
        }

        let mut loaded = LoadedTools::default();
        let mut calls: HashMap<String, Call> = HashMap::new();
        for message in &self.messages {
            match message["role"].as_str().unwrap_or_default() {
                "assistant" => {
                    for call in message["tool_calls"].as_array().into_iter().flatten() {
                        if let Some(id) = call["id"].as_str() {
                            register(
                                &mut calls,
                                id,
                                call["function"]["name"].as_str() == Some("ToolLoad"),
                            );
                        }
                    }
                    for block in message["content"].as_array().into_iter().flatten() {
                        if block["type"] == "tool_use" {
                            if let Some(id) = block["id"].as_str() {
                                register(
                                    &mut calls,
                                    id,
                                    block["name"].as_str() == Some("ToolLoad"),
                                );
                            }
                        }
                    }
                }
                // OpenAI tool results live in their own tool messages.
                "tool" => {
                    let Some(id) = message["tool_call_id"].as_str() else {
                        continue;
                    };
                    if take(&mut calls, id) != Some(true) {
                        continue;
                    }
                    if let Some(text) = message["content"].as_str() {
                        Self::absorb_loaded(text, &mut loaded);
                    } else if let Some(parts) = message["content"].as_array() {
                        for part in parts {
                            if let Some(text) = part["text"].as_str() {
                                Self::absorb_loaded(text, &mut loaded);
                            }
                        }
                    }
                }
                // Anthropic results arrive as tool_result blocks in a user turn.
                "user" => {
                    for block in message["content"].as_array().into_iter().flatten() {
                        if block["type"] != "tool_result" {
                            continue;
                        }
                        let Some(id) = block["tool_use_id"].as_str() else {
                            continue;
                        };
                        let was_search = take(&mut calls, id) == Some(true);
                        // An errored call is finished; it never grants a tool.
                        if !was_search || block["is_error"] == true {
                            continue;
                        }
                        if let Some(text) = block["content"].as_str() {
                            Self::absorb_loaded(text, &mut loaded);
                        } else if let Some(parts) = block["content"].as_array() {
                            for part in parts {
                                if let Some(text) = part["text"].as_str() {
                                    Self::absorb_loaded(text, &mut loaded);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        // Added, not replaced: a later turn on this same executor keeps what it
        // already learned, and the settings still decide what is reachable.
        self.loaded_tools.extend(loaded.order);
    }

    /// Desktop may submit display-only history. The durable tool row binds an
    /// assistant call to its result, independently of that display history.
    pub(super) fn restore_persisted_loaded_tools(&mut self) -> Result<()> {
        let Some(history) = self.session_search_storage() else {
            return Ok(());
        };
        let started = std::time::Instant::now();
        let results = history.loaded_tool_results().map_err(|error| {
            crate::db::write_boundary_context("restore loaded tools", history.id(), started, error)
        })?;
        let mut loaded = LoadedTools::default();
        for output in results {
            Self::absorb_loaded(&output, &mut loaded);
        }
        self.loaded_tools.extend(loaded.order);
        Ok(())
    }

    /// Reads a stored ToolLoad result. Only the structured marker of a
    /// successful search is accepted.
    pub(super) fn absorb_loaded(text: &str, loaded: &mut LoadedTools) {
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if value["success"] != true {
            return;
        }
        if let Some(names) = value["loaded_tools"].as_array() {
            loaded.extend(names.iter().filter_map(|name| {
                let name = name.as_str()?;
                // TaskOutput was folded into TaskGet and the duplicate
                // plan_mode entry is retired. An old stored search result must
                // not make either retired name reachable again.
                (!matches!(name, "TaskOutput" | "plan_mode")).then(|| name.to_owned())
            }));
        }
    }

    /// The loading policy gate for a call that is about to run. Current switches
    /// and the request being answered must both allow it: a resident tool that
    /// the user turns into on-demand loses that exposure even though the older
    /// request still lists it, so it must be searched again.
    pub(super) fn loading_violation(&self, name: &str) -> Option<String> {
        // A legacy dispatch alias follows the loading policy of the current
        // name it was folded into; otherwise it would bypass disabled and
        // not-loaded checks that only know about TaskGet.
        let canonical = crate::permissions::patterns::canonical_tool_name(name);
        if self.host_tool.as_deref() == Some(name) {
            return None;
        }
        // An agent allowlist is a hard restriction, not a deferred tool: name
        // that instead of promising the tool on a later request.
        if self.allowed_tools.as_ref().is_some_and(|names| {
            !names
                .iter()
                .any(|granted| granted == name || granted == canonical)
        }) {
            return Some(format!("{name} is not allowed for this agent."));
        }
        let customization = match self.customization() {
            Ok(customization) => customization,
            Err(error) => return Some(format!("Tool settings could not be read: {error:#}")),
        };
        if !self.builtin_names().contains(canonical) {
            // An MCP tool follows its server's state before the legacy switch.
            if let Some(server) = crate::mcp::states::server_of(name) {
                match crate::mcp::states::effective(&self.mcp_states, server) {
                    McpState::UserOnly => {
                        return Some(format!(
                            "{name} is set to user-only; the model cannot call it."
                        ))
                    }
                    McpState::Off => return Some(format!("{name} is turned off.")),
                    McpState::OnDemand if !self.loaded_tools.contains(name) => {
                        return Some(format!(
                            "{name} is not loaded; pass its exact name in the ToolLoad names array first."
                        ))
                    }
                    McpState::OnDemand
                        if !customization.is_disabled(name)
                            && self
                                .exposed_tools
                                .as_ref()
                                .is_some_and(|tools| !tools.contains(name)) =>
                    {
                        return Some(format!(
                            "{name} becomes callable from the next model request."
                        ))
                    }
                    McpState::User | McpState::OnDemand => {}
                }
            }
            // MCP and host names were never part of the switches, but a legacy
            // entry that turned one off still does.
            return customization
                .is_disabled(name)
                .then(|| format!("{name} is turned off in the tool settings."));
        }
        let loading = customization.loading(canonical);
        if !loading.enabled && !loading.on_demand {
            return Some(format!("{canonical} is turned off in the tool settings."));
        }
        let in_request = self
            .exposed_tools
            .as_ref()
            .is_none_or(|names| names.contains(canonical));
        if loading.enabled {
            // A resident tool can only be called if this response carried it;
            // one enabled after the request started waits for the next.
            return (!in_request).then(|| {
                format!("{canonical} is not part of this response; it becomes available from the next model request.")
            });
        }
        // On demand. A restricted agent with no discovery entry receives its
        // granted tools directly, which is the one case that needs no search.
        let granted_directly = self.restricted_without_discovery()
            && self.allowed_tools.as_ref().is_some_and(|names| {
                names
                    .iter()
                    .any(|granted| granted == name || granted == canonical)
            });
        if in_request && (granted_directly || self.loaded_tools.contains(canonical)) {
            return None;
        }
        Some(if self.loaded_tools.contains(canonical) {
            format!("{canonical} becomes callable from the next model request.")
        } else {
            format!(
                "{canonical} is not loaded. Pass its exact name in the ToolLoad names array and use it in the next request."
            )
        })
    }

    /// Whether the current agent may use this tool at all.
    pub(super) fn tool_is_allowed(&self, name: &str) -> bool {
        self.allowed_tools
            .as_ref()
            .is_none_or(|names| names.iter().any(|granted| granted == name))
    }

    /// Both the request directory and ToolLoad use the same eligibility rule.
    fn tool_is_loadable(
        &self,
        tool: &crate::tools::ToolDefinition,
        customization: &crate::services::customization::Customization,
        exposed: &std::collections::HashSet<String>,
    ) -> bool {
        // Built-ins follow their own switches. MCP tools follow the server and
        // the legacy disabled list.
        let on_demand = match crate::mcp::states::server_of(&tool.name) {
            Some(server) => {
                !customization.is_disabled(&tool.name)
                    && crate::mcp::states::effective(&self.mcp_states, server) == McpState::OnDemand
            }
            None => {
                let loading = customization.loading(&tool.name);
                loading.on_demand && !loading.enabled
            }
        };
        on_demand
            && !exposed.contains(&tool.name)
            && !self.loaded_tools.contains(&tool.name)
            && self.tool_is_allowed(&tool.name)
    }

    fn tool_is_available_to_call(
        &self,
        name: &str,
        customization: &crate::services::customization::Customization,
        exposed: &std::collections::HashSet<String>,
    ) -> bool {
        if !self.tool_is_allowed(name) {
            return false;
        }
        let in_request = self.exposed_tools.is_none() || exposed.contains(name);
        if let Some(server) = crate::mcp::states::server_of(name) {
            return !customization.is_disabled(name)
                && match crate::mcp::states::effective(&self.mcp_states, server) {
                    McpState::User => in_request,
                    McpState::OnDemand => self.loaded_tools.contains(name),
                    McpState::Off | McpState::UserOnly => false,
                };
        }
        let loading = customization.loading(name);
        (loading.enabled && in_request) || (loading.on_demand && self.loaded_tools.contains(name))
    }

    fn unavailable_reason(
        &self,
        name: &str,
        customization: &crate::services::customization::Customization,
    ) -> &'static str {
        if !self.tool_is_allowed(name) {
            "not allowed for this agent"
        } else if let Some(server) = crate::mcp::states::server_of(name) {
            if customization.is_disabled(name) {
                "disabled by tool settings"
            } else if crate::mcp::states::effective(&self.mcp_states, server) != McpState::OnDemand
            {
                "its MCP server is not set to on-demand"
            } else {
                "not loadable in this request"
            }
        } else {
            let loading = customization.loading(name);
            if !loading.enabled && !loading.on_demand {
                "disabled by tool settings"
            } else {
                "not loadable in this request"
            }
        }
    }

    /// The system prompt sent with this request. The loadable-tool and skill
    /// lists travel in the first user message, not here.
    pub(super) fn request_system_prompt(
        &self,
        tools: &[crate::tools::ToolDefinition],
    ) -> Option<String> {
        let mut prompt = self.system_prompt.clone().unwrap_or_default();
        if let Some(slot) = self.file_editing_slot {
            slot.render(&mut prompt, tools);
        }
        if let Some(rule) = self.deep_confirmation_rule {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str("You are in deep reasoning mode. ");
            prompt.push_str(rule);
        }
        if !self.session_system_rules.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&self.session_system_rules);
        }
        if !self.permission_host_available {
            prompt.push_str(
                "\n\n# Interactive user\n- Interactive user: no (do not call AskUserQuestion)",
            );
        }
        (!prompt.trim().is_empty()).then_some(prompt)
    }

    /// Validate the full list before granting any definitions to the next request.
    pub(super) async fn execute_tool_load(&mut self, tool_input: &Value) -> (Value, String, bool) {
        let names = match tool_load_names(tool_input) {
            Ok(names) => names,
            Err(error) => return (tool_input.clone(), error.to_string(), true),
        };
        let customization = match self.customization() {
            Ok(customization) => customization,
            Err(error) => {
                return (
                    tool_input.clone(),
                    format!("Tool settings could not be read: {error:#}"),
                    true,
                )
            }
        };
        let mut catalog = self.builtin_catalog();
        catalog.extend(self.mcp_tools.iter().filter(|tool| !is_resource_tool(&tool.name)).cloned());
        let catalog = customization.described(catalog);
        let exposed = self.exposed_tools.clone().unwrap_or_default();
        let mut loaded = Vec::new();
        let mut already_available = Vec::new();
        let mut unknown = Vec::new();
        let mut unavailable = Vec::new();
        let mut expanded_names: Vec<&str> = Vec::with_capacity(names.len());
        for name in names {
            if matches!(name, "computer_use" | "computer-use") {
                expanded_names.push(crate::tools::cua_repl::CUA_JS_NAME);
                expanded_names.push(crate::tools::cua_repl::CUA_JS_RESET_NAME);
            } else {
                expanded_names.push(name);
            }
        }
        // `cua_js_reset` is only useful with `cua_js`. Loading it later changes
        // the tool list a second time, which invalidates the provider's prompt
        // cache, so it rides along whenever it can be loaded.
        if expanded_names.contains(&crate::tools::cua_repl::CUA_JS_NAME)
            && !expanded_names.contains(&crate::tools::cua_repl::CUA_JS_RESET_NAME)
            && catalog.iter().any(|tool| {
                tool.name == crate::tools::cua_repl::CUA_JS_RESET_NAME
                    && self.tool_is_loadable(tool, &customization, &exposed)
            })
        {
            expanded_names.push(crate::tools::cua_repl::CUA_JS_RESET_NAME);
        }
        let mut seen = std::collections::HashSet::new();
        for name in expanded_names.into_iter().filter(|name| seen.insert(*name)) {
            match catalog.iter().find(|tool| tool.name == name) {
                None => unknown.push(name),
                Some(tool) if self.tool_is_loadable(tool, &customization, &exposed) => {
                    loaded.push(tool);
                }
                Some(_) if self.tool_is_available_to_call(name, &customization, &exposed) => {
                    already_available.push(name);
                }
                Some(_) => unavailable.push((name, self.unavailable_reason(name, &customization))),
            }
        }
        if !unknown.is_empty() || !unavailable.is_empty() {
            let mut errors = Vec::new();
            if !unknown.is_empty() {
                errors.push(format!("Unknown tools: {}.", unknown.join(", ")));
            }
            if !unavailable.is_empty() {
                let details = unavailable
                    .iter()
                    .map(|(name, reason)| format!("{name} ({reason})"))
                    .collect::<Vec<_>>();
                errors.push(format!("Unavailable tools: {}.", details.join(", ")));
            }
            let result = json!({
                "success": false,
                "loaded_tools": [],
                "tools": [],
                "unknown": unknown,
                "unavailable": unavailable.iter().map(|(name, reason)| json!({"name": name, "reason": reason})).collect::<Vec<_>>(),
                "content": errors.join(" "),
            });
            return (tool_input.clone(), result.to_string(), true);
        }
        self.loaded_tools
            .extend(loaded.iter().map(|tool| tool.name.clone()));
        let names: Vec<&str> = loaded.iter().map(|tool| tool.name.as_str()).collect();
        let mut content = Vec::new();
        if !names.is_empty() {
            content.push(format!(
                "Loaded {}. Available from the next request.",
                names.join(", ")
            ));
        }
        if !already_available.is_empty() {
            content.push(format!(
                "Already available: {}.",
                already_available.join(", ")
            ));
        }
        // Sent as its own user reminder, like OcrImage's, so the model reads it
        // as an instruction for the next step rather than as tool output.
        // Only when the skill can be loaded: a disabled skill would send the
        // model to a call that fails with "Unknown skill".
        if names.contains(&crate::tools::cua_repl::CUA_JS_NAME)
            && self.model_can_load_skill("computer-use")
        {
            self.pending_tool_load_reminders.push(
                "<system-reminder>Before writing `cua_js` code, call `Skill({\"skill\": \"computer-use\"})` to load the `computer-use` skill for exact API return shapes, AX-first workflows, and confirmation boundaries.</system-reminder>".to_owned(),
            );
        }
        if names.contains(&"OcrImage") {
            self.pending_tool_load_reminders
                .push(crate::tools::ocr::build_ocr_tool_load_reminder());
        }
        let result = json!({
            "success": true,
            "loaded_tools": names,
            "already_available": already_available,
            "tools": loaded,
            "content": content.join(" "),
        });
        (tool_input.clone(), result.to_string(), false)
    }

    /// The user's overrides, read again for every request and every call so a
    /// saved change applies without a restart. Damage is reported instead of
    /// quietly reopening every tool. An executor without a data directory has
    /// no file to read, so it uses the same defaults as a fresh install.
    pub(super) fn customization(&self) -> Result<crate::services::customization::Customization> {
        let base = match self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)
        {
            Some(root) => match &self.mode_override {
                Some(mode) => crate::services::customization::load(root)?.with_mode(mode),
                None => crate::services::customization::load_for_workspace(
                    root,
                    std::path::Path::new(&self.workspace_cwd),
                )?,
            },
            None => Default::default(),
        };
        Ok(base.with_browser_available(self.browser.is_some())
            .with_edit_profile(self.edit_tool_profile))
    }

    /// Every built-in tool this environment can offer, before the loading
    /// policy and before MCP or the user's own tools are added.
    pub(super) fn builtin_catalog(&self) -> Vec<crate::tools::ToolDefinition> {
        let mut tools = get_tool_definitions();
        tools.extend(self.mcp_tools.iter().filter(|tool| is_resource_tool(&tool.name)).cloned());
        if self.mcp_registry.is_none() || self.delegation_depth != 0 || self.mode_override.is_some() {
            tools.retain(|tool| tool.name != "McpInstall");
        }
        if self.session_search_storage().is_none() {
            tools.retain(|tool| tool.name != crate::tools::context_search::NAME);
        }
        if !self.goal_proposals_available() {
            tools.retain(|tool| tool.name != "ProposeGoal");
        }
        if !self.compaction_requests_available() {
            tools.retain(|tool| tool.name != "CompactContext" && tool.name != "Restart");
        }
        if self.search_config_path.is_some() && self.delegation_depth < 2 {
            let mut definitions = delegation::definitions();
            // The model cannot choose a type it was never told exists. The
            // block depends only on the saved definitions, so repeated
            // requests carry the same text and keep the prompt cache valid.
            if let Some(listing) = self.agent_type_listing("Available agent types (subagent_type):")
            {
                for definition in &mut definitions {
                    definition.description.push_str(&listing);
                }
            }
            if !self.runtime_agents.is_empty() {
                let catalog = self
                    .runtime_agents
                    .iter()
                    .map(|agent| {
                        format!("{}: {}", agent.definition.id, agent.definition.description)
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                for definition in &mut definitions {
                    definition
                        .description
                        .push_str(&format!(" Run-local agents: {catalog}"));
                }
            }
            tools.extend(definitions);
        }
        if self.search_config_path.is_some() && self.delegation_depth == 0 {
            tools.push(script_workflow::definition());
        }
        adapt_tools(tools, self.prompt_profile)
    }

    /// The agent-type block under `heading`, or None when the saved definitions
    /// cannot be read so the description stays as it is.
    pub(super) fn agent_type_listing(&self, heading: &str) -> Option<String> {
        let root = crate::data_layout::data_root_of(self.search_config_path.as_deref()?)?;
        match crate::services::session_messages::context(root)
            .and_then(|context| crate::services::agents::list(&context))
        {
            Ok(definitions) => Some(agent_type_listing(&definitions, heading)),
            Err(error) => {
                tracing::warn!(%error, "Could not list agent types for the Agent tool description");
                None
            }
        }
    }

    pub(super) fn builtin_names(&self) -> &std::collections::HashSet<String> {
        self.builtin_names.get_or_init(|| {
            self.builtin_catalog()
                .into_iter()
                .map(|tool| tool.name)
                .collect()
        })
    }

    /// Whether a built-in tool is currently enabled or loadable via `ToolLoad`.
    pub(super) fn tool_available_or_loadable(&self, name: &str) -> bool {
        if !self.builtin_names().contains(name) || !self.tool_is_allowed(name) {
            return false;
        }
        let Ok(customization) = self.customization() else {
            return false;
        };
        let loading = customization.loading(name);
        loading.enabled || loading.on_demand
    }

    /// Whether the dedicated `Python` tool is currently enabled or loadable
    /// via `ToolLoad` in this executor.
    pub(super) fn python_tool_available_or_loadable(&self) -> bool {
        self.tool_available_or_loadable("Python")
    }

    /// Whether the dedicated `Grep` tool is currently enabled or loadable
    /// via `ToolLoad` in this executor.
    pub(super) fn grep_tool_available_or_loadable(&self) -> bool {
        self.tool_available_or_loadable("Grep")
    }

    /// Which file read/search alternatives the shell coaching notices may name.
    pub(super) fn read_alternatives(&self) -> ReadAlternatives {
        ReadAlternatives {
            tools: ["Read", "Grep", "Glob"]
                .iter()
                .all(|name| self.tool_available_or_loadable(name)),
            shell: crate::tools::brush_shell::internal_role_enabled(),
        }
    }

    /// Whether `TodoWrite` is currently enabled or loadable via `ToolLoad`.
    pub(super) fn todo_write_available_or_loadable(&self) -> bool {
        if !self.builtin_names().contains("TodoWrite") || !self.tool_is_allowed("TodoWrite") {
            return false;
        }
        let Ok(customization) = self.customization() else {
            return false;
        };
        let loading = customization.loading("TodoWrite");
        loading.enabled || loading.on_demand
    }

    /// Whether a restricted agent can reach its granted tools without a
    /// discovery entry. The allow list itself is never widened.
    fn restricted_without_discovery(&self) -> bool {
        self.allowed_tools
            .as_ref()
            .is_some_and(|names| !names.iter().any(|name| name == "ToolLoad"))
    }

    /// Builds the tool list and the system prompt for one request from a single
    /// settings and catalog snapshot, so the schemas the model receives and the
    /// directory it reads describe the same state. Execution still re-reads the
    /// settings and rechecks permission when a tool is actually called.
    pub(super) fn prepare_request(&self) -> Result<PreparedRequest> {
        let customization = self.customization()?;
        let catalog = customization.described(self.builtin_catalog());
        let tools = self.prepare_tool_definitions(&customization, catalog)?;
        let system_prompt = self.request_system_prompt(&tools);
        Ok(PreparedRequest {
            anthropic_cache_breakpoints: None,
            tools,
            system_prompt,
        })
    }

    pub(crate) fn tool_definitions(&self) -> Result<Vec<crate::tools::ToolDefinition>> {
        let customization = self.customization()?;
        let catalog = customization.described(self.builtin_catalog());
        self.prepare_tool_definitions(&customization, catalog)
    }

    /// What the next request carries: core tools, the tools that are on demand
    /// and already loaded, then MCP and the user's own tools. The same defaults
    /// apply whether or not a settings file exists.
    fn prepare_tool_definitions(
        &self,
        customization: &crate::services::customization::Customization,
        catalog: Vec<crate::tools::ToolDefinition>,
    ) -> Result<Vec<crate::tools::ToolDefinition>> {
        let restricted = self.restricted_without_discovery();
        let allowed = |name: &str| self.tool_is_allowed(name);
        let mut tools: Vec<_> = catalog
            .into_iter()
            .filter(|tool| {
                customization.exposes(&tool.name, &self.loaded_tools)
                    || (restricted
                        && customization.loading(&tool.name).on_demand
                        && allowed(&tool.name))
            })
            .collect();
        // A legacy entry outside the built-in catalog keeps its old "off"
        // meaning; built-ins are already handled by the switches above. An MCP
        // tool follows its server's state: resident only for `user`, and for
        // `on-demand` once ToolLoad loaded it.
        tools.extend(
            self.mcp_tools
                .iter()
                .filter(|tool| !is_resource_tool(&tool.name))
                .filter(|tool| !customization.is_disabled(&tool.name))
                .filter(|tool| match crate::mcp::states::server_of(&tool.name) {
                    None => true,
                    Some(server) => match crate::mcp::states::effective(&self.mcp_states, server) {
                        McpState::User => true,
                        McpState::OnDemand => self.loaded_tools.contains(&tool.name),
                        McpState::Off | McpState::UserOnly => false,
                    },
                })
                .cloned(),
        );
        let mut tools = customization.described(tools);
        tools.extend(
            customization
                .custom_tools
                .iter()
                .filter(|tool| tool.enabled)
                .map(|tool| crate::tools::ToolDefinition {
                    summary: None,
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                }),
        );
        tools.retain(|tool| allowed(&tool.name));
        if self.super_agent_role.is_router() {
            tools.retain(|tool| !crate::super_agent::crp::is_forbidden_router_tool(&tool.name));
        }
        // A custom definition cannot publish a host-owned Tester tool to another role.
        tools.retain(|t| {
            t.name != "CrpRunTest"
                && !(t.name == "CrpSubmit"
                    && self.super_agent_member == Some(crate::super_agent::MemberRole::Tester))
        });
        if crate::ocr::policy::image_mode(&self.provider.model)
            == crate::ocr::policy::ImageMode::Preserve
        {
            if let Some(read_tool) = tools.iter_mut().find(|t| t.name == "Read") {
                if !read_tool
                    .description
                    .contains(crate::tools::read::VISION_PDF_VERIFY_HINT)
                {
                    read_tool
                        .description
                        .push_str(crate::tools::read::VISION_PDF_VERIFY_HINT);
                }
            }
        }
        if self.super_agent.is_some() {
            let names: std::collections::HashSet<String> =
                tools.iter().map(|tool| tool.name.clone()).collect();
            let mut definitions = crate::super_agent::crp::definitions(
                self.super_agent_role,
                self.super_agent_member,
            );
            if self.super_agent_member == Some(crate::super_agent::MemberRole::Tester) {
                if let Some((_, binding)) = self.super_agent.as_ref().and_then(|runtime| {
                    crate::super_agent::tester::assignment::authority(runtime).ok()
                }) {
                    definitions.extend(
                        crate::super_agent::tester::schema::definitions(&binding.scope.turn)
                            .into_iter()
                            .filter(|d| allowed(&d.name)),
                    );
                }
            }
            tools.extend(
                definitions
                    .into_iter()
                    .filter(|tool| !names.contains(&tool.name)),
            );
        }
        // Agent is deferred by default, so a model that wants to pick a type
        // cannot see the list. While Agent is absent from this request but the
        // model could still load it, ToolLoad carries the same list. Once
        // Agent is in the request (resident or loaded) only Agent carries it.
        let agent_loadable = self.builtin_names().contains("Agent")
            && customization.loading("Agent").on_demand
            && allowed("Agent");
        if agent_loadable
            && !tools.iter().any(|tool| tool.name == "Agent")
            && tools.iter().any(|tool| tool.name == "ToolLoad")
        {
            if let Some(listing) = self
                .agent_type_listing("Agent types (subagent_type), available after loading Agent:")
            {
                for tool in &mut tools {
                    if tool.name == "ToolLoad" {
                        tool.description.push_str(&listing);
                    }
                }
            }
        }
        // The resident tools keep one alphabetical order that a rediscovery or
        // registry reordering cannot rewrite. Tools that exist only because
        // ToolLoad loaded them follow in load order, so loading one never moves
        // a resident tool or rewrites the request prefix the provider cached.
        let mut resident = Vec::with_capacity(tools.len());
        let mut deferred = Vec::new();
        for tool in tools {
            let resident_without_loading = match crate::mcp::states::server_of(&tool.name) {
                Some(server) => {
                    crate::mcp::states::effective(&self.mcp_states, server) != McpState::OnDemand
                }
                // The user's own tools and the Super Agent tools never go
                // through ToolLoad, so they count as resident whenever they
                // reached this list.
                None if !self.builtin_names().contains(&tool.name) => true,
                None => {
                    let loading = customization.loading(&tool.name);
                    loading.enabled || (restricted && loading.on_demand && allowed(&tool.name))
                }
            };
            if resident_without_loading {
                resident.push(tool);
            } else {
                deferred.push(tool);
            }
        }
        resident.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.description.cmp(&b.description))
        });
        for name in self.loaded_tools.iter() {
            if let Some(index) = deferred.iter().position(|tool| &tool.name == name) {
                resident.push(deferred.remove(index));
            }
        }
        // A host can mark a tool loaded without a load order (a durable job or
        // a test); those definitions stay deterministic after the ordered ones.
        deferred.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.description.cmp(&b.description))
        });
        resident.extend(deferred);
        Ok(resident)
    }

    pub(super) fn goal_proposals_available(&self) -> bool {
        if !self.local_goal_frontend
            || self.delegation_depth != 0
            || self.subagent_hook_context.is_some()
        {
            return false;
        }
        match (
            &self.goal_db,
            &self.conv_id,
            &self.permission_manager,
            self.search_config_path
                .as_deref()
                .and_then(crate::data_layout::data_root_of),
        ) {
            (Some(db), Some(session), Some(permissions), Some(root)) => {
                crate::services::goal_proposals::available(
                    db,
                    session,
                    root,
                    std::path::Path::new(&self.workspace_cwd),
                    permissions,
                )
            }
            _ => false,
        }
    }

    pub(super) fn compaction_requests_available(&self) -> bool {
        self.context_usage.is_some()
            && self.delegation_depth == 0
            && self.subagent_hook_context.is_none()
            && self.session_search_storage().is_some()
            && self.conv_id.is_some()
    }

    pub(super) async fn refresh_mcp_tools(&mut self) -> Result<()> {
        // Capture generation before reading states and tools so a concurrent
        // toggle during discovery is picked up on the next iteration.
        self.mcp_generation = self
            .mcp_registry
            .as_ref()
            .map_or(0, |registry| registry.generation());
        self.mcp_tools.clear();
        self.builtin_names.take();
        self.mcp_read_only_tools.clear();
        if let Some(registry) = &self.mcp_registry {
            let (tools, read_only) = discover_mcp_tools(registry).await?;
            self.mcp_tools = tools;
            self.mcp_read_only_tools = read_only;
        }
        // Read once per turn next to the discovery, so a saved change or active
        // mode applies to this request without another lookup per tool.
        self.mcp_states = self
            .search_config_path
            .as_deref()
            .and_then(crate::data_layout::data_root_of)
            .map(|root| {
                crate::modes::effective_mcp_states_for_tools_in_workspace(
                    root,
                    Some(std::path::Path::new(&self.workspace_cwd)),
                    self.mcp_tools.iter().map(|tool| tool.name.as_str()),
                )
            })
            .unwrap_or_default();
        Ok(())
    }

    fn active_mcp_tool_states(&self) -> std::collections::BTreeMap<String, McpState> {
        let customization = self.customization().unwrap_or_default();
        let mut active = std::collections::BTreeMap::new();
        for tool in &self.mcp_tools {
            if customization.is_disabled(&tool.name) || !self.tool_is_allowed(&tool.name) {
                continue;
            }
            let Some(server) = crate::mcp::states::server_of(&tool.name) else {
                continue;
            };
            let state = crate::mcp::states::effective(&self.mcp_states, server);
            if matches!(state, McpState::User | McpState::OnDemand) {
                active.insert(tool.name.clone(), state);
            }
        }
        active
    }

    /// Refresh MCP tools mid-turn if `McpServerManager` changed since the last sync,
    /// pruning disabled tools from `loaded_tools` and returning an optional
    /// `<system-reminder>` describing newly available or removed tools.
    pub(super) async fn sync_mcp_tools_if_changed(&mut self) -> Result<Option<String>> {
        let Some(registry) = &self.mcp_registry else {
            return Ok(None);
        };
        if registry.generation() == self.mcp_generation {
            return Ok(None);
        }
        let before = self.active_mcp_tool_states();
        self.refresh_mcp_tools().await?;
        let mcp_names: std::collections::HashSet<&str> =
            self.mcp_tools.iter().map(|tool| tool.name.as_str()).collect();
        self.loaded_tools.retain(|name| {
            let Some(server) = crate::mcp::states::server_of(name) else {
                return true;
            };
            mcp_names.contains(name)
                && matches!(
                    crate::mcp::states::effective(&self.mcp_states, server),
                    McpState::User | McpState::OnDemand
                )
        });
        let after = self.active_mcp_tool_states();
        let added: Vec<String> = after
            .iter()
            .filter(|(name, _)| !before.contains_key(*name))
            .map(|(name, state)| {
                if *state == McpState::OnDemand {
                    format!("{name} (via ToolLoad)")
                } else {
                    name.clone()
                }
            })
            .collect();
        let removed: Vec<String> = before
            .keys()
            .filter(|name| !after.contains_key(*name))
            .cloned()
            .collect();
        if added.is_empty() && removed.is_empty() {
            return Ok(None);
        }
        let mut lines = vec![
            "<system-reminder>".to_owned(),
            "MCP tools changed mid-turn:".to_owned(),
        ];
        if !added.is_empty() {
            lines.push(format!("Now available: {}", added.join(", ")));
        }
        if !removed.is_empty() {
            lines.push(format!(
                "No longer available (disabled or stopped): {}",
                removed.join(", ")
            ));
        }
        lines.push("</system-reminder>".to_owned());
        Ok(Some(lines.join("\n")))
    }
}
