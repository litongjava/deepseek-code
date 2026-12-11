//! User overrides of the system prompt and tools, shared by Desktop and the CLI.
//! Saved as one JSON file in the data directory and read at the start of each use,
//! so a change applies to the next model request without a restart.
use crate::tools::ToolDefinition;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};

const FILE: &str = "customization.json";
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 3600;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptMode {
    /// The built-in prompt, unchanged.
    #[default]
    Default,
    /// The built-in prompt followed by the user's text.
    Append,
    /// The user's text instead of the built-in prompt.
    Replace,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemPrompt {
    pub mode: PromptMode,
    pub text: String,
}

/// A tool the user adds: the model's input arrives as JSON on the command's
/// standard input and in `TOOL_INPUT`, and its standard output is the result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub command: String,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn enabled_by_default() -> bool {
    true
}

/// Tools that load by default. Every other built-in is available on demand, so
/// the model asks ToolLoad for it before the request that uses it. WebFetch is
/// left out on purpose: the `web-fetch` agent reads pages in its own context.
pub const CORE_TOOLS: &[&str] = &[
    "Bash",
    "Read",
    "Write",
    "Edit",
    "Grep",
    "Glob",
    "Agent",
    "SendMessage",
    "Skill",
    "ToolLoad",
    "CompactContext",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "TaskGet",
    "TaskStop",
    "TodoRead",
    "TodoWrite",
    "WebSearch",
    "WebFetch",
];

/// Logical setting name representing the model-selected file editing tools
/// (`ApplyPatch` for OpenAI-family sessions, `Edit` + `Write` otherwise).
pub const FILE_EDIT_TOOL_NAME: &str = "FileEdit";

/// Concrete built-in file editing tools managed by [`EditToolProfile`].
pub const FILE_EDIT_MEMBERS: &[&str] = &["ApplyPatch", "Edit", "Write"];

/// Whether `name` is one of the concrete edit tools governed by `FileEdit`.
pub fn is_file_edit_member(name: &str) -> bool {
    FILE_EDIT_MEMBERS.contains(&name)
}

/// Whether the name belongs to the default core set. The list only decides the
/// defaults; both switches stay editable for every tool.
pub fn is_core_tool(name: &str) -> bool {
    name == FILE_EDIT_TOOL_NAME || CORE_TOOLS.contains(&name)
}

/// The two independent switches of one built-in tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolLoading {
    /// Load by default: every request carries the definition.
    pub enabled: bool,
    /// The model may load this tool by exact name with ToolLoad.
    pub on_demand: bool,
}

/// Per-session default edit tool profile locked at session creation time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditToolProfile {
    /// Pre-existing sessions created before profiles existed: keep historical
    /// defaults (Edit/Write resident, ApplyPatch on-demand).
    #[default]
    Legacy,
    /// OpenAI-family sessions: ApplyPatch resident; Edit and Write hidden from
    /// the model unless explicitly overridden in `customization.json`.
    ApplyPatch,
    /// Non-OpenAI-family sessions: Edit and Write resident; ApplyPatch hidden
    /// from the model unless explicitly overridden in `customization.json`.
    EditWrite,
}

impl EditToolProfile {
    pub fn from_model(model: &str) -> Self {
        if is_openai_family_model(model) {
            Self::ApplyPatch
        } else {
            Self::EditWrite
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::ApplyPatch => "apply_patch",
            Self::EditWrite => "edit_write",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "legacy" => Some(Self::Legacy),
            "apply_patch" => Some(Self::ApplyPatch),
            "edit_write" => Some(Self::EditWrite),
            _ => None,
        }
    }
}

/// Returns whether a model identifier belongs to the OpenAI model family
/// (`gpt*`, `chatgpt*`, `codex*`, `o1`/`o3`/`o4` series), ignoring any
/// `provider::` or `vendor/` prefix.
pub fn is_openai_family_model(model: &str) -> bool {
    let bare = model
        .trim()
        .rsplit_once("::")
        .map_or(model.trim(), |(_, name)| name)
        .rsplit_once('/')
        .map_or_else(
            || {
                model
                    .trim()
                    .rsplit_once("::")
                    .map_or(model.trim(), |(_, name)| name)
            },
            |(_, name)| name,
        )
        .to_ascii_lowercase();
    if bare.starts_with("gpt") || bare.starts_with("chatgpt") || bare.starts_with("codex") {
        return true;
    }
    for prefix in ["o1", "o3", "o4"] {
        if let Some(rest) = bare.strip_prefix(prefix) {
            if rest.is_empty()
                || rest.starts_with('-')
                || rest.starts_with('.')
                || rest.starts_with('_')
            {
                return true;
            }
        }
    }
    false
}

/// The switches used when the user has no override for this built-in tool.
pub fn default_loading(name: &str) -> ToolLoading {
    if name == "ListDir" {
        return ToolLoading { enabled: false, on_demand: false };
    }
    ToolLoading { enabled: is_core_tool(name), on_demand: true }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Customization {
    pub system_prompt: SystemPrompt,
    pub disabled_tools: Vec<String>,
    pub tool_descriptions: BTreeMap<String, String>,
    /// Text for the loadable-tool listing, per tool. Shown as written (only
    /// whitespace collapsed) and never cut; it wins over the tool's own
    /// `summary` and over the complete description.
    pub tool_summaries: BTreeMap<String, String>,
    pub custom_tools: Vec<CustomTool>,
    /// Explicit switches per built-in tool. A missing entry follows the default.
    pub tool_loading: BTreeMap<String, ToolLoading>,
    /// The tools the active mode offers, or `None` when it follows these
    /// settings. It comes from `modes.json` and is never saved here.
    #[serde(skip)]
    pub mode_tools: Option<BTreeSet<String>>,
}

pub fn path(data_dir: &Path) -> PathBuf {
    crate::data_layout::DataLayout::from_root(&data_dir).config_file(FILE)
}

/// A missing file means no customization. A damaged one is reported, not ignored,
/// so disabled tools can never silently come back.
pub fn load(data_dir: &Path) -> Result<Customization> {
    match std::fs::read(path(data_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("Invalid {FILE}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Customization::default()),
        Err(error) => Err(error.into()),
    }
}

/// The settings as they apply in `workspace`, limited by its active mode.
pub fn load_for_workspace(data_dir: &Path, workspace: &Path) -> Result<Customization> {
    let mode = crate::modes::active_mode_for_workspace(data_dir, Some(workspace));
    Ok(load(data_dir)?.with_mode(&mode))
}

fn write(data_dir: &Path, customization: &Customization, builtin: &[String]) -> Result<()> {
    customization.validate(builtin)?;
    let path = path(data_dir);
    let directory = path.parent().context("Customization has no parent")?;
    std::fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec_pretty(customization)?)?;
    file.persist(path)?;
    Ok(())
}

/// A whole-file write, used by tests and by hosts that hold every field.
/// It normalizes the legacy tool entries.
pub fn save(data_dir: &Path, customization: &Customization, builtin: &[String]) -> Result<()> {
    write(data_dir, &customization.migrate(builtin), builtin)
}

/// Saves only the prompt half. The tool half stays byte-for-byte as it was, so
/// saving a prompt never migrates a legacy tool entry or writes a draft.
pub fn save_prompt(data_dir: &Path, prompt: &SystemPrompt, builtin: &[String]) -> Result<Customization> {
    let mut next = load(data_dir)?;
    next.system_prompt = prompt.clone();
    write(data_dir, &next, builtin)?;
    Ok(next)
}

/// Saves only the tool half. A built-in switch the payload does not mention
/// keeps its effective value, so a legacy entry is folded into the switches
/// instead of being lost; legacy names are then dropped from `disabled_tools`.
pub fn save_tools(data_dir: &Path, submitted: &Customization, builtin: &[String]) -> Result<Customization> {
    let mut next = load(data_dir)?;
    for name in builtin {
        if let Some(explicit) = submitted.tool_loading.get(name) {
            next.tool_loading.insert(name.clone(), *explicit);
        }
    }
    if let Some(explicit) = submitted.tool_loading.get(FILE_EDIT_TOOL_NAME) {
        next.set_file_edit_loading(*explicit);
    }
    next.tool_descriptions = submitted.tool_descriptions.clone();
    next.tool_summaries = submitted.tool_summaries.clone();
    next.custom_tools = submitted.custom_tools.clone();
    // Both lists are folded, so a legacy name neither the page nor the file
    // mentions is never turned back on by accident. Names outside the catalog
    // keep their old meaning and are carried through unchanged.
    next.disabled_tools.extend(submitted.disabled_tools.iter().cloned());
    next.disabled_tools.sort();
    next.disabled_tools.dedup();
    let next = next.migrate(builtin);
    write(data_dir, &next, builtin)?;
    Ok(next)
}

/// Updates the unified `FileEdit` switches, clearing any per-tool overrides for
/// `ApplyPatch`, `Edit`, and `Write`. Restoring the default (`resident, on
/// demand`) removes the explicit entry so `EditToolProfile` decides per model.
pub fn save_file_edit(data_dir: &Path, loading: ToolLoading, builtin: &[String]) -> Result<Customization> {
    let mut next = load(data_dir)?;
    next.set_file_edit_loading(loading);
    let next = next.migrate(builtin);
    write(data_dir, &next, builtin)?;
    Ok(next)
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_alphabetic())
        && name.len() <= 64
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        && !name.starts_with("mcp__")
}

impl Customization {
    pub fn validate(&self, builtin: &[String]) -> Result<()> {
        ensure!(
            self.system_prompt.mode != PromptMode::Replace || !self.system_prompt.text.trim().is_empty(),
            "The replacement system prompt cannot be empty"
        );
        let mut seen = std::collections::HashSet::new();
        for tool in &self.custom_tools {
            ensure!(valid_name(&tool.name), "Invalid tool name: {}. Use letters, digits, _ and -, starting with a letter", tool.name);
            ensure!(!builtin.contains(&tool.name), "{} is already a built-in tool", tool.name);
            ensure!(seen.insert(tool.name.as_str()), "Duplicate tool name: {}", tool.name);
            ensure!(!tool.description.trim().is_empty(), "{} needs a description", tool.name);
            ensure!(!tool.command.trim().is_empty(), "{} needs a command", tool.name);
            ensure!(tool.input_schema["type"] == "object", "{}: the input schema must be a JSON object schema", tool.name);
            ensure!(tool.timeout_secs.is_none_or(|secs| (1..=MAX_TIMEOUT_SECS).contains(&secs)), "{}: the timeout must be 1 to {MAX_TIMEOUT_SECS} seconds", tool.name);
        }
        Ok(())
    }

    /// Legacy entries. A tool disabled before the switches existed keeps its
    /// "off by default" intent but is still discoverable through ToolLoad.
    pub fn is_disabled(&self, name: &str) -> bool {
        self.disabled_tools.iter().any(|disabled| disabled == name)
    }

    /// Applies a mode: its tool list, and no MCP resource tools when it enables
    /// no MCP server.
    pub fn with_mode(self, mode: &crate::modes::ModeConfig) -> Self {
        let mut custom = self.with_mode_tools(&mode.tools);
        if mode
            .mcp_servers
            .selected_items()
            .is_some_and(|servers| servers.is_empty())
        {
            for name in ["ListMcpResources", "ReadMcpResource"] {
                if !custom.is_disabled(name) {
                    custom.disabled_tools.push(name.to_owned());
                }
            }
        }
        custom
    }

    /// Limits the tools to the ones a mode selected. The user's own tools that
    /// it leaves out are dropped and refused like a disabled one.
    pub fn with_mode_tools(mut self, filter: &crate::modes::ResourceFilter) -> Self {
        let Some(selected) = filter.selected_items() else {
            return self;
        };
        let (kept, dropped): (Vec<_>, Vec<_>) = std::mem::take(&mut self.custom_tools)
            .into_iter()
            .partition(|tool| selected.contains(&tool.name));
        self.custom_tools = kept;
        self.disabled_tools
            .extend(dropped.into_iter().map(|tool| tool.name));
        let mut mode_tools: BTreeSet<String> = selected.iter().cloned().collect();
        if mode_tools.contains(FILE_EDIT_TOOL_NAME) {
            mode_tools.extend(FILE_EDIT_MEMBERS.iter().map(|name| (*name).to_owned()));
        }
        self.mode_tools = Some(mode_tools);
        self
    }

    /// Whether any concrete file edit tool (`ApplyPatch`, `Edit`, `Write`) has
    /// an explicit per-tool override in `customization.json`.
    pub fn has_explicit_file_edit_override(&self) -> bool {
        FILE_EDIT_MEMBERS
            .iter()
            .any(|name| self.tool_loading.contains_key(*name) || self.is_disabled(name))
    }

    /// Effective switches for the unified `FileEdit` entry.
    pub fn file_edit_loading(&self) -> ToolLoading {
        if self.mode_tools.is_some() {
            let member_loadings: Vec<ToolLoading> = FILE_EDIT_MEMBERS
                .iter()
                .map(|member| self.concrete_loading(member))
                .collect();
            return ToolLoading {
                enabled: member_loadings.iter().any(|l| l.enabled),
                on_demand: member_loadings.iter().any(|l| l.on_demand),
            };
        }
        if let Some(explicit) = self.tool_loading.get(FILE_EDIT_TOOL_NAME) {
            return *explicit;
        }
        if self.has_explicit_file_edit_override() {
            let member_loadings: Vec<ToolLoading> = FILE_EDIT_MEMBERS
                .iter()
                .map(|member| self.saved_loading(member))
                .collect();
            return ToolLoading {
                enabled: member_loadings.iter().any(|l| l.enabled),
                on_demand: member_loadings.iter().any(|l| l.on_demand),
            };
        }
        default_loading(FILE_EDIT_TOOL_NAME)
    }

    /// Sets the unified `FileEdit` switches and clears individual `ApplyPatch` /
    /// `Edit` / `Write` overrides so `EditToolProfile` can decide per model.
    pub fn set_file_edit_loading(&mut self, loading: ToolLoading) {
        for member in FILE_EDIT_MEMBERS {
            self.tool_loading.remove(*member);
        }
        self.disabled_tools
            .retain(|name| !is_file_edit_member(name) && name != FILE_EDIT_TOOL_NAME);
        if loading == default_loading(FILE_EDIT_TOOL_NAME) {
            self.tool_loading.remove(FILE_EDIT_TOOL_NAME);
        } else {
            self.tool_loading
                .insert(FILE_EDIT_TOOL_NAME.to_owned(), loading);
        }
    }

    /// The switches that apply to a built-in tool: the saved ones, limited by
    /// the active mode. A tool the mode selects is always usable, so one that is
    /// off in the settings, or that nothing could load, is resident.
    pub fn loading(&self, name: &str) -> ToolLoading {
        if crate::mcp::tool_executor::is_resource_tool(name) && self.is_disabled(name) {
            return ToolLoading { enabled: false, on_demand: false };
        }
        if name == FILE_EDIT_TOOL_NAME {
            return self.file_edit_loading();
        }
        self.concrete_loading(name)
    }

    fn concrete_loading(&self, name: &str) -> ToolLoading {
        let saved = self.saved_loading(name);
        let Some(selected) = &self.mode_tools else {
            return saved;
        };
        let off = ToolLoading {
            enabled: false,
            on_demand: false,
        };
        if !selected.contains(name) {
            return off;
        }
        // With both edit styles selected, the session's edit profile decides.
        let usable = |other: &str| selected.contains(other) && self.saved_loading(other) != off;
        let replaced = match name {
            "ApplyPatch" => usable("Edit") || usable("Write"),
            "Edit" | "Write" => usable("ApplyPatch"),
            _ => false,
        };
        if saved == off && replaced {
            return off;
        }
        let loader = selected.contains("ToolLoad") && self.saved_loading("ToolLoad").enabled;
        ToolLoading {
            enabled: saved.enabled || !saved.on_demand || !loader,
            on_demand: saved.on_demand,
        }
    }

    /// The saved switches, in this order: the explicit entry, the legacy list,
    /// then the core/non-core default.
    fn saved_loading(&self, name: &str) -> ToolLoading {
        if let Some(explicit) = self.tool_loading.get(name) {
            return *explicit;
        }
        if self.is_disabled(name) {
            return ToolLoading { enabled: false, on_demand: true };
        }
        default_loading(name)
    }

    /// Whether the next request carries this tool. A tool that is only on
    /// demand appears once ToolLoad loaded it in this session.
    pub fn exposes(&self, name: &str, loaded: &BTreeSet<String>) -> bool {
        let loading = self.loading(name);
        loading.enabled || (loading.on_demand && loaded.contains(name))
    }

    /// Can the model use this built-in now or load it in a later request?
    /// Agents with no loader receive their allowed on-demand tools directly.
    pub(crate) fn can_offer_builtin(
        &self,
        name: &str,
        allowed: Option<&[String]>,
        already_loaded: bool,
    ) -> bool {
        let permits = |tool: &str| allowed.is_none_or(|names| names.iter().any(|n| n == tool));
        let loading = self.loading(name);
        permits(name)
            && (loading.enabled
                || (loading.on_demand
                    && (already_loaded
                        || !permits("ToolLoad")
                        || self.loading("ToolLoad").enabled)))
    }

    /// Runtime default only; never persist health as a user preference.
    pub(crate) fn with_browser_available(mut self, available: bool) -> Self {
        if available && !self.is_disabled("Browser") {
            self.tool_loading.entry("Browser".into()).or_insert(ToolLoading {
                enabled: true,
                on_demand: true,
            });
        }
        self
    }

    pub fn custom_tool(&self, name: &str) -> Option<&CustomTool> {
        self.custom_tools.iter().find(|tool| tool.enabled && tool.name == name)
    }

    /// Writes each built-in's effective switches explicitly and drops their
    /// legacy names, so one file no longer mixes the two representations.
    /// Unknown or non-built-in names are left exactly as they were.
    pub fn migrate(&self, builtin: &[String]) -> Customization {
        let mut next = self.clone();
        for name in builtin {
            let explicit = self.tool_loading.contains_key(name);
            if explicit || self.is_disabled(name) || self.loading(name) != default_loading(name) {
                next.tool_loading.insert(name.clone(), self.loading(name));
            }
        }
        next.disabled_tools.retain(|name| !builtin.contains(name));
        next
    }

    /// The definitions with the user's description overrides applied, in their
    /// original order. The caller decides which ones are visible.
    pub fn described(&self, tools: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
        tools
            .into_iter()
            .map(|mut tool| {
                if let Some(description) = self.tool_descriptions.get(&tool.name).filter(|text| !text.trim().is_empty()) {
                    tool.description = description.clone();
                }
                tool
            })
            .collect()
    }

    /// The text the loadable-tool reminder shows for this tool. The user's
    /// `tool_summaries` entry wins, then the user's `tool_descriptions` override,
    /// then the tool's own `summary`, and finally its complete description. The
    /// reminder collapses the result to one line without cutting it.
    pub fn listing_text<'a>(&'a self, tool: &'a ToolDefinition) -> &'a str {
        [
            self.tool_summaries.get(&tool.name).map(String::as_str),
            self.tool_descriptions.get(&tool.name).map(String::as_str),
            tool.summary.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|text| !text.is_empty())
        .unwrap_or(&tool.description)
    }

    /// Applies a session's edit tool profile to built-in edit tools that the
    /// user has not explicitly overridden in `tool_loading` (or legacy
    /// `disabled_tools`). Explicit user configuration always wins.
    pub fn with_edit_profile(mut self, profile: EditToolProfile) -> Self {
        let file_edit = self.tool_loading.get(FILE_EDIT_TOOL_NAME).copied();
        let active_loading = file_edit.unwrap_or_else(|| default_loading(FILE_EDIT_TOOL_NAME));
        let mut set_default = |name: &str, loading: ToolLoading| {
            let has_explicit = self.tool_loading.contains_key(name)
                || self.disabled_tools.iter().any(|tool| tool == name);
            if !has_explicit {
                self.tool_loading.insert(name.to_owned(), loading);
            }
        };
        match profile {
            EditToolProfile::Legacy => {
                if let Some(loading) = file_edit {
                    set_default("Edit", loading);
                    set_default("Write", loading);
                    if !loading.enabled && !loading.on_demand {
                        set_default("ApplyPatch", loading);
                    }
                }
            }
            EditToolProfile::ApplyPatch => {
                set_default("ApplyPatch", active_loading);
                set_default(
                    "Edit",
                    ToolLoading {
                        enabled: false,
                        on_demand: false,
                    },
                );
                set_default(
                    "Write",
                    ToolLoading {
                        enabled: false,
                        on_demand: false,
                    },
                );
            }
            EditToolProfile::EditWrite => {
                set_default("Edit", active_loading);
                set_default("Write", active_loading);
                set_default(
                    "ApplyPatch",
                    ToolLoading {
                        enabled: false,
                        on_demand: false,
                    },
                );
            }
        }
        self
    }

    /// The advertised tools, then the user's own enabled ones.
    pub fn apply(&self, tools: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
        let mut tools = self.described(tools);
        tools.extend(self.custom_tools.iter().filter(|tool| tool.enabled).map(|tool| ToolDefinition {
            summary: None,
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
        }));
        tools
    }
}

/// Runs an added tool with the session's working directory and the user's rights.
pub async fn run_custom_tool(tool: &CustomTool, input: &Value, cwd: &str) -> Result<Value> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let payload = input.to_string();
    let mut command = if cfg!(windows) {
        let mut command = tokio::process::Command::new("powershell");
        // Read the JSON payload and files as UTF-8, not the ANSI code page.
        command.args(["-NoProfile", "-Command", &crate::tools::powershell_command(&tool.command)]);
        command
    } else {
        let mut command = tokio::process::Command::new("sh");
        command.args(["-c", &tool.command]);
        command
    };
    let mut child = command
        .current_dir(cwd)
        .env("TOOL_INPUT", &payload)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Cannot start tool {}", tool.name))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that ignores its input may close the pipe first.
        let _ = stdin.write_all(payload.as_bytes()).await;
    }
    let seconds = tool.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    let output = tokio::time::timeout(Duration::from_secs(seconds), child.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("Tool {} timed out after {seconds}s", tool.name))??;
    let text = |bytes: &[u8]| String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_OUTPUT_BYTES)]).into_owned();
    ensure!(
        output.status.success(),
        "Tool {} failed with {}: {}",
        tool.name,
        output.status,
        text(&output.stderr).trim()
    );
    Ok(json!({"stdout": text(&output.stdout), "success": true, "exit_code": 0}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, command: &str) -> CustomTool {
        CustomTool {
            name: name.into(),
            description: "Test tool".into(),
            input_schema: json!({"type":"object","properties":{"text":{"type":"string"}}}),
            command: command.into(),
            enabled: true,
            timeout_secs: None,
        }
    }

    fn definition(name: &str) -> ToolDefinition {
        ToolDefinition { summary: None, name: name.into(), description: "original".into(), input_schema: json!({"type":"object"}) }
    }

    #[test]
    fn apply_edits_descriptions_and_adds_tools() {
        let mut customization = Customization::default();
        customization.tool_descriptions.insert("Read".into(), "edited".into());
        customization.tool_descriptions.insert("Grep".into(), "  ".into());
        customization.custom_tools.push(tool("shout", "cat"));
        let mut off = tool("quiet", "cat");
        off.enabled = false;
        customization.custom_tools.push(off);
        let tools = customization.apply(vec![definition("Read"), definition("Grep")]);
        let summary: Vec<_> = tools.iter().map(|tool| (tool.name.as_str(), tool.description.as_str())).collect();
        assert_eq!(summary, [("Read", "edited"), ("Grep", "original"), ("shout", "Test tool")]);
        assert!(customization.custom_tool("shout").is_some());
        assert!(customization.custom_tool("quiet").is_none());
    }

    #[test]
    fn listing_text_prefers_the_user_summary_then_the_tool_summary_then_the_description() {
        let mut customization = Customization::default();
        let mut written = definition("Read");
        written.summary = Some("Read one file".into());
        assert_eq!(customization.listing_text(&written), "Read one file");
        // A description override stays visible in the listing, as before.
        customization.tool_descriptions.insert("Read".into(), "Read the whole file".into());
        assert_eq!(customization.listing_text(&written), "Read the whole file");
        // The dedicated listing text wins over both.
        customization.tool_summaries.insert("Read".into(), "Read a file for me".into());
        assert_eq!(customization.listing_text(&written), "Read a file for me");
        // A blank override never hides the fallback.
        customization.tool_summaries.insert("Read".into(), "  ".into());
        assert_eq!(customization.listing_text(&written), "Read the whole file");
        // Without either, the complete description is the listing text.
        assert_eq!(customization.listing_text(&definition("Grep")), "original");
    }

    #[test]
    fn only_core_tools_load_by_default_and_every_tool_stays_discoverable() {
        assert_eq!(
            CORE_TOOLS,
            [
                "Bash",
                "Read",
                "Write",
                "Edit",
                "Grep",
                "Glob",
                "Agent",
                "SendMessage",
                "Skill",
                "ToolLoad",
                "CompactContext",
                "AskUserQuestion",
                "EnterPlanMode",
                "ExitPlanMode",
                "TaskGet",
                "TaskStop",
                "TodoRead",
                "TodoWrite",
                "WebSearch",
                "WebFetch",
            ]
        );
        for name in CORE_TOOLS {
            assert_eq!(default_loading(name), ToolLoading { enabled: true, on_demand: true }, "{name}");
        }
        for name in ["Monitor", "NotebookEdit", "Workflow", "cua_js", "cua_js_reset", "ProposeGoal"] {
            assert!(!is_core_tool(name), "{name}");
            assert_eq!(default_loading(name), ToolLoading { enabled: false, on_demand: true }, "{name}");
        }
        assert!(!is_core_tool("ListDir"));
        assert_eq!(default_loading("ListDir"), ToolLoading { enabled: false, on_demand: false });
        // A tool added later keeps the non-core default.
        assert!(!is_core_tool("SomeFutureTool"));
    }

    #[test]
    fn the_two_switches_are_independent() {
        let mut customization = Customization::default();
        let none = BTreeSet::new();
        assert!(customization.exposes("Grep", &none));
        assert!(!customization.exposes("ListDir", &none));
        // Legacy "disabled" no longer blocks discovery.
        customization.disabled_tools.push("Grep".into());
        assert_eq!(customization.loading("Grep"), ToolLoading { enabled: false, on_demand: true });
        assert!(!customization.exposes("Grep", &none));
        let loaded: BTreeSet<String> = ["Grep".to_owned()].into_iter().collect();
        assert!(customization.exposes("Grep", &loaded));
        // Both off means unavailable even after a load.
        customization.tool_loading.insert("Grep".into(), ToolLoading { enabled: false, on_demand: false });
        assert!(!customization.exposes("Grep", &loaded));
        // Turning discovery off leaves a loaded tool in place.
        customization.tool_loading.insert("ListDir".into(), ToolLoading { enabled: true, on_demand: false });
        assert_eq!(customization.loading("ListDir"), ToolLoading { enabled: true, on_demand: false });
        assert!(customization.exposes("ListDir", &none));
    }

    #[test]
    fn damaged_switch_entries_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            r#"{"tool_loading":{"Grep":{"enabled":false}}}"#,
            r#"{"tool_loading":{"Grep":{"enabled":"no","on_demand":true}}}"#,
            r#"{"tool_loading":{"Grep":true}}"#,
        ] {
            crate::data_layout::write_config_file(path(dir.path()), body).unwrap();
            assert!(load(dir.path()).is_err(), "{body}");
        }
    }

    #[test]
    fn saving_migrates_legacy_entries_once_and_keeps_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let builtin = vec!["Grep".to_owned(), "WebFetch".to_owned()];
        let legacy = Customization {
            disabled_tools: vec!["Grep".into(), "WebFetch".into(), "mcp__old__tool".into()],
            ..Default::default()
        };
        save(dir.path(), &legacy, &builtin).unwrap();
        let saved = load(dir.path()).unwrap();
        assert_eq!(saved.tool_loading["Grep"], ToolLoading { enabled: false, on_demand: true });
        assert_eq!(saved.disabled_tools, ["mcp__old__tool"]);
        // A second save changes nothing.
        save(dir.path(), &saved, &builtin).unwrap();
        assert_eq!(load(dir.path()).unwrap(), saved);
    }

    #[test]
    fn saving_only_prompts_never_migrates_the_tool_half() {
        let dir = tempfile::tempdir().unwrap();
        let builtin = vec!["Write".to_owned(), "Glob".to_owned()];
        let legacy = json!({"disabled_tools":["Write","Glob","mcp__old__tool"],
            "tool_descriptions":{"Glob":"search with the old name"}});
        crate::data_layout::write_config_file(path(dir.path()), legacy.to_string()).unwrap();

        let prompt = SystemPrompt { mode: PromptMode::Append, text: "Be brief".into() };
        let saved = save_prompt(dir.path(), &prompt, &builtin).unwrap();
        assert_eq!(saved.system_prompt, prompt);
        assert!(saved.tool_loading.is_empty(), "a prompt save must not migrate");
        assert_eq!(saved.disabled_tools, ["Write", "Glob", "mcp__old__tool"]);
        assert_eq!(load(dir.path()).unwrap(), saved);
    }

    #[test]
    fn saving_only_tools_folds_untouched_legacy_entries_and_keeps_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let builtin = vec!["Write".to_owned(), "Glob".to_owned()];
        let legacy = json!({"disabled_tools":["Write","Glob","mcp__old__tool"],
            "tool_descriptions":{"Glob":"search with the old name"}});
        crate::data_layout::write_config_file(path(dir.path()), legacy.to_string()).unwrap();

        // The page only touched Glob and kept the old description.
        let submitted = Customization {
            tool_descriptions: BTreeMap::from([("Glob".to_owned(), "search with the old name".to_owned())]),
            disabled_tools: vec!["mcp__old__tool".into()],
            tool_loading: BTreeMap::from([("Glob".to_owned(), ToolLoading { enabled: true, on_demand: true })]),
            ..Default::default()
        };
        let saved = save_tools(dir.path(), &submitted, &builtin).unwrap();
        // Write was never mentioned, so its legacy value survives as a switch.
        assert_eq!(saved.tool_loading["Write"], ToolLoading { enabled: false, on_demand: true });
        assert_eq!(saved.tool_loading["Glob"], ToolLoading { enabled: true, on_demand: true });
        assert_eq!(saved.disabled_tools, ["mcp__old__tool"]);
        assert_eq!(saved.tool_descriptions["Glob"], "search with the old name");
        assert_eq!(load(dir.path()).unwrap(), saved);

        // Saving the same tool half again does not drift.
        let again = save_tools(dir.path(), &saved, &builtin).unwrap();
        assert_eq!(again, saved);

        // A later prompt save leaves these switches alone.
        let prompt = SystemPrompt { mode: PromptMode::Replace, text: "Only this".into() };
        let after = save_prompt(dir.path(), &prompt, &builtin).unwrap();
        assert_eq!(after.tool_loading, saved.tool_loading);
        assert_eq!(after.disabled_tools, saved.disabled_tools);
    }

    #[test]
    fn invalid_settings_are_rejected_and_never_saved() {
        let dir = tempfile::tempdir().unwrap();
        let builtin = vec!["Read".to_owned()];
        let with = |tool: CustomTool| Customization { custom_tools: vec![tool], ..Default::default() };
        let mut no_schema = tool("ok", "cat");
        no_schema.input_schema = json!({"type":"string"});
        let mut long = tool("ok", "cat");
        long.timeout_secs = Some(MAX_TIMEOUT_SECS + 1);
        for (bad, message) in [
            (with(tool("1bad", "cat")), "Invalid tool name"),
            (with(tool("bad name", "cat")), "Invalid tool name"),
            (with(tool("mcp__x", "cat")), "Invalid tool name"),
            (with(tool("Read", "cat")), "already a built-in"),
            (with(tool("ok", " ")), "needs a command"),
            (with(no_schema), "JSON object schema"),
            (with(long), "timeout"),
            (Customization { custom_tools: vec![tool("a", "x"), tool("a", "y")], ..Default::default() }, "Duplicate"),
            (Customization { system_prompt: SystemPrompt { mode: PromptMode::Replace, text: " ".into() }, ..Default::default() }, "cannot be empty"),
        ] {
            let error = save(dir.path(), &bad, &builtin).unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
        }
        assert!(!path(dir.path()).exists());
    }

    #[test]
    fn settings_survive_a_save_and_damage_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), Customization::default());
        let saved = Customization {
            system_prompt: SystemPrompt { mode: PromptMode::Append, text: "Be brief".into() },
            disabled_tools: vec!["Write".into()],
            custom_tools: vec![tool("shout", "cat")],
            ..Default::default()
        };
        save(dir.path(), &saved, &[]).unwrap();
        assert_eq!(load(dir.path()).unwrap(), saved);
        std::fs::write(path(dir.path()), "{broken").unwrap();
        assert!(load(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_tools_receive_input_and_report_failures() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_str().unwrap();
        let input = json!({"text":"hello"});
        let stdin = run_custom_tool(&tool("a", "cat"), &input, cwd).await.unwrap();
        assert_eq!(stdin["stdout"], input.to_string());
        let env = run_custom_tool(&tool("a", "printf %s \"$TOOL_INPUT\"; pwd >&2"), &input, cwd).await.unwrap();
        assert_eq!(env["stdout"], input.to_string());
        let failed = run_custom_tool(&tool("a", "echo nope >&2; exit 3"), &input, cwd).await.unwrap_err().to_string();
        assert!(failed.contains("nope"), "{failed}");
        let mut slow = tool("a", "sleep 30");
        slow.timeout_secs = Some(1);
        assert!(run_custom_tool(&slow, &input, cwd).await.unwrap_err().to_string().contains("timed out"));
    }

    #[test]
    fn edit_tool_profile_selects_openai_family_and_respects_user_overrides() {
        for model in [
            "gpt-5",
            "openai::gpt-6.2-astra",
            "azure/GPT-4o",
            "o1",
            "o3-mini",
            "o4-mini",
            "codex-mini",
            "chatgpt-4o-latest",
        ] {
            assert!(is_openai_family_model(model), "expected OpenAI family: {model}");
            assert_eq!(EditToolProfile::from_model(model), EditToolProfile::ApplyPatch);
        }
        for model in [
            "deepseek-chat",
            "deepseek::deepseek-reasoner",
            "claude-sonnet-4-5",
            "gemini-2.5-pro",
            "o3d-custom",
        ] {
            assert!(!is_openai_family_model(model), "unexpected OpenAI family: {model}");
            assert_eq!(EditToolProfile::from_model(model), EditToolProfile::EditWrite);
        }

        // ApplyPatch profile: ApplyPatch resident; Edit/Write invisible.
        let openai = Customization::default().with_edit_profile(EditToolProfile::ApplyPatch);
        assert_eq!(openai.loading("ApplyPatch"), ToolLoading { enabled: true, on_demand: true });
        assert_eq!(openai.loading("Edit"), ToolLoading { enabled: false, on_demand: false });
        assert_eq!(openai.loading("Write"), ToolLoading { enabled: false, on_demand: false });

        // EditWrite profile: Edit/Write resident; ApplyPatch invisible.
        let other = Customization::default().with_edit_profile(EditToolProfile::EditWrite);
        assert_eq!(other.loading("ApplyPatch"), ToolLoading { enabled: false, on_demand: false });
        assert_eq!(other.loading("Edit"), ToolLoading { enabled: true, on_demand: true });
        assert_eq!(other.loading("Write"), ToolLoading { enabled: true, on_demand: true });

        // Explicit user override always wins.
        let mut custom = Customization::default();
        custom.tool_loading.insert("Edit".into(), ToolLoading { enabled: true, on_demand: true });
        let merged = custom.with_edit_profile(EditToolProfile::ApplyPatch);
        assert_eq!(merged.loading("Edit"), ToolLoading { enabled: true, on_demand: true });
        assert_eq!(merged.loading("Write"), ToolLoading { enabled: false, on_demand: false });
        assert_eq!(merged.loading("ApplyPatch"), ToolLoading { enabled: true, on_demand: true });
    }

    #[test]
    fn a_mode_limits_built_in_and_custom_tools() {
        use crate::modes::ResourceFilter;
        let tool = |name: &str| CustomTool {
            name: name.into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
            command: "true".into(),
            enabled: true,
            timeout_secs: None,
        };
        let base = Customization {
            custom_tools: vec![tool("Mine"), tool("Other")],
            ..Default::default()
        };
        let pick = |names: &[&str]| {
            base.clone().with_mode_tools(&ResourceFilter::selected(
                names.iter().map(|name| (*name).to_owned()),
            ))
        };
        let usable = |custom: &Customization, name: &str| {
            let loading = custom.loading(name);
            (loading.enabled, loading.on_demand)
        };
        assert_eq!(base.clone().with_mode_tools(&ResourceFilter::All), base);
        // A mode without MCP servers also drops the MCP resource tools.
        let store = crate::modes::ModesStore::default();
        for (id, hidden) in [("code", false), ("bash", true), ("pi", true)] {
            let custom = base.clone().with_mode(store.get(id).unwrap());
            assert_eq!(custom.is_disabled("ListMcpResources"), hidden, "{id}");
            assert_eq!(custom.is_disabled("ReadMcpResource"), hidden, "{id}");
        }

        let pi = pick(&["Bash", "Read", "Edit", "Write", "Mine"]);
        assert!(pi.loading("Bash").enabled && pi.loading("Edit").enabled);
        for name in ["Grep", "ToolLoad", "Agent", "ApplyPatch", "ListDir"] {
            assert_eq!(usable(&pi, name), (false, false), "{name}");
        }
        assert!(pi.custom_tool("Mine").is_some() && !pi.is_disabled("Mine"));
        assert!(pi.custom_tool("Other").is_none() && pi.is_disabled("Other"));
        // An OpenAI model has no Edit by default; a mode without ApplyPatch
        // still provides what it lists.
        let openai = pi.with_edit_profile(EditToolProfile::ApplyPatch);
        assert!(openai.loading("Edit").enabled && openai.loading("Write").enabled);
        // With both styles selected the profile still decides.
        let both = pick(&["Edit", "Write", "ApplyPatch"]);
        let openai = both.clone().with_edit_profile(EditToolProfile::ApplyPatch);
        assert!(openai.loading("ApplyPatch").enabled && !openai.loading("Edit").enabled);
        let other = both.with_edit_profile(EditToolProfile::EditWrite);
        assert!(!other.loading("ApplyPatch").enabled && other.loading("Edit").enabled);
        // Without ToolLoad a selected on-demand tool is resident.
        assert!(pick(&["SQLite"]).loading("SQLite").enabled);
        assert_eq!(usable(&pick(&["SQLite", "ToolLoad"]), "SQLite"), (false, true));
        // A tool that is off in the settings is usable where a mode selects it.
        assert!(pick(&["ListDir", "ToolLoad"]).loading("ListDir").enabled);
        // Selecting FileEdit in a mode expands to all three members so the
        // session's edit profile picks ApplyPatch vs Edit+Write per model.
        let file_edit_mode = pick(&["Bash", "FileEdit"]);
        let openai = file_edit_mode.clone().with_edit_profile(EditToolProfile::ApplyPatch);
        assert!(openai.loading("ApplyPatch").enabled);
        assert!(!openai.loading("Edit").enabled && !openai.loading("Write").enabled);
        let other = file_edit_mode.with_edit_profile(EditToolProfile::EditWrite);
        assert!(!other.loading("ApplyPatch").enabled);
        assert!(other.loading("Edit").enabled && other.loading("Write").enabled);
    }

    #[test]
    fn file_edit_switch_propagates_through_edit_profile_and_clears_member_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let builtin: Vec<String> = ["ApplyPatch", "Edit", "Write", "Read"]
            .into_iter()
            .map(str::to_owned)
            .collect();

        // Start with explicit per-tool overrides that would otherwise block EditToolProfile.
        let mut custom = Customization::default();
        custom.tool_loading.insert(
            "ApplyPatch".into(),
            ToolLoading {
                enabled: false,
                on_demand: true,
            },
        );
        custom.tool_loading.insert(
            "Edit".into(),
            ToolLoading {
                enabled: true,
                on_demand: true,
            },
        );
        save(dir.path(), &custom, &builtin).unwrap();

        // Setting FileEdit to on-demand clears individual overrides and applies to the model's profile.
        let on_demand = ToolLoading {
            enabled: false,
            on_demand: true,
        };
        let saved = save_file_edit(dir.path(), on_demand, &builtin).unwrap();
        assert!(!saved.has_explicit_file_edit_override());
        assert_eq!(saved.tool_loading.get(FILE_EDIT_TOOL_NAME), Some(&on_demand));

        let openai = saved.clone().with_edit_profile(EditToolProfile::ApplyPatch);
        assert_eq!(openai.loading("ApplyPatch"), on_demand);
        assert_eq!(
            openai.loading("Edit"),
            ToolLoading {
                enabled: false,
                on_demand: false
            }
        );

        let other = saved.clone().with_edit_profile(EditToolProfile::EditWrite);
        assert_eq!(other.loading("Edit"), on_demand);
        assert_eq!(other.loading("Write"), on_demand);
        assert_eq!(
            other.loading("ApplyPatch"),
            ToolLoading {
                enabled: false,
                on_demand: false
            }
        );

        // Restoring FileEdit to the default removes the explicit entry so EditToolProfile decides automatically.
        let restored = save_file_edit(
            dir.path(),
            ToolLoading {
                enabled: true,
                on_demand: true,
            },
            &builtin,
        )
        .unwrap();
        assert!(!restored.tool_loading.contains_key(FILE_EDIT_TOOL_NAME));
        assert!(!restored.has_explicit_file_edit_override());
        let openai = restored.with_edit_profile(EditToolProfile::ApplyPatch);
        assert_eq!(
            openai.loading("ApplyPatch"),
            ToolLoading {
                enabled: true,
                on_demand: true
            }
        );
        assert_eq!(
            openai.loading("Edit"),
            ToolLoading {
                enabled: false,
                on_demand: false
            }
        );
    }
}
