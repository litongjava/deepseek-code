//! Mode profiles stored in `<data dir>/config/modes.json`.
//!
//! A mode controls which tools, MCP servers and skills are active during
//! sessions. The built-in modes are always present: `code` is the default and
//! inherits everything enabled globally, `bash` offers only Bash, and `pi`
//! offers only Bash, Read, Edit and Write.
use crate::mcp::states::{self as mcp_states, McpState};
use crate::mcp::tool_executor::normalize_name;
use crate::skills::states::{self as skill_states, SkillState};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const DEFAULT_MODE_ID: &str = "code";
const BASH_MODE_ID: &str = "bash";
const PI_MODE_ID: &str = "pi";
const FILE_NAME: &str = "modes.json";

fn default_mode_id() -> String {
    DEFAULT_MODE_ID.to_owned()
}

/// Which tools, MCP servers or skills a mode enables.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ResourceFilter {
    /// Inherit all globally enabled resources.
    #[default]
    All,
    /// Enable only the listed resource IDs / skill names.
    Selected {
        #[serde(default)]
        items: Vec<String>,
    },
}

impl ResourceFilter {
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    pub fn selected(items: impl IntoIterator<Item = String>) -> Self {
        let mut unique: Vec<String> = items
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        unique.sort();
        Self::Selected { items: unique }
    }

    pub fn selected_items(&self) -> Option<&[String]> {
        match self {
            Self::All => None,
            Self::Selected { items } => Some(items),
        }
    }

    pub fn allows_exact(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Selected { items } => items.iter().any(|item| item == name),
        }
    }

    pub fn allows_mcp_server(&self, server: &str) -> bool {
        match self {
            Self::All => true,
            Self::Selected { items } => {
                let target = normalize_name(server);
                items.iter().any(|item| normalize_name(item) == target)
            }
        }
    }

    fn normalize(&mut self) {
        if let Self::Selected { items } = self {
            let unique: BTreeSet<String> = items
                .drain(..)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect();
            *items = unique.into_iter().collect();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub mcp_servers: ResourceFilter,
    #[serde(default)]
    pub skills: ResourceFilter,
    /// Built-in tools and the user's own tools, by exact name. MCP tools follow
    /// `mcp_servers`.
    #[serde(default)]
    pub tools: ResourceFilter,
}

impl ModeConfig {
    pub fn default_code() -> Self {
        Self {
            id: DEFAULT_MODE_ID.to_owned(),
            name: "Code".to_owned(),
            description: "Default coding mode".to_owned(),
            mcp_servers: ResourceFilter::All,
            skills: ResourceFilter::All,
            tools: ResourceFilter::All,
        }
    }

    /// A built-in mode with a fixed set of tools and no MCP servers or skills.
    fn with_only_tools(id: &str, name: &str, description: &str, tools: &[&str]) -> Self {
        Self {
            id: id.to_owned(),
            name: name.to_owned(),
            description: description.to_owned(),
            mcp_servers: ResourceFilter::selected([]),
            skills: ResourceFilter::selected([]),
            tools: ResourceFilter::selected(tools.iter().map(|tool| (*tool).to_owned())),
        }
    }

    /// The built-in modes as shipped, in display order.
    fn builtins() -> Vec<Self> {
        vec![
            Self::default_code(),
            Self::with_only_tools(BASH_MODE_ID, "Bash", "Only the Bash tool", &["Bash"]),
            Self::with_only_tools(
                PI_MODE_ID,
                "Pi",
                "Only Bash, Read, Edit and Write",
                &["Bash", "Read", "Edit", "Write"],
            ),
        ]
    }

    pub fn is_builtin(&self) -> bool {
        [DEFAULT_MODE_ID, BASH_MODE_ID, PI_MODE_ID].contains(&self.id.as_str())
    }

    /// What the model is told when this mode limits the tools. The built-in
    /// prompt names tools that such a mode leaves out.
    pub fn tool_guidance(&self) -> Option<String> {
        let tools = self.tools.selected_items()?;
        // FileEdit can expand to different concrete tools for each session.
        let mut names: Vec<_> = tools
            .iter()
            .map(String::as_str)
            .filter(|name| {
                *name != "FileEdit" && !crate::services::customization::is_file_edit_member(name)
            })
            .collect();
        if names.len() != tools.len() {
            names.push("file editing (only the tools offered with this request)");
        }
        let list = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        Some(format!(
            "# Tools in this mode\nThe user chose the `{}` mode, which limits the built-in tools to: {list}. Instructions elsewhere that name any other built-in tool do not apply. Do the same work with the tools you have; for example, read, search and edit files through Bash when no dedicated tool is available.",
            self.id
        ))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModesStore {
    #[serde(default = "default_mode_id")]
    pub active_mode: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspace_modes: BTreeMap<String, String>,
    #[serde(default)]
    pub modes: Vec<ModeConfig>,
}

impl Default for ModesStore {
    fn default() -> Self {
        Self {
            active_mode: DEFAULT_MODE_ID.to_owned(),
            workspace_modes: BTreeMap::new(),
            modes: ModeConfig::builtins(),
        }
    }
}

/// Normalize a workspace path into a stable lookup key across invocations.
pub fn normalize_workspace_key(workspace: &Path) -> String {
    let resolved = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        // Keep Windows drive root like "C:/" intact.
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }
    #[cfg(windows)]
    {
        normalized = normalized.to_lowercase();
    }
    normalized
}

impl ModesStore {
    pub fn normalize(&mut self) {
        let mut seen = BTreeSet::new();
        let mut builtins = ModeConfig::builtins();
        let mut custom = Vec::new();
        for mut mode in self.modes.drain(..) {
            mode.id = mode.id.trim().to_owned();
            if mode.id.is_empty() || !seen.insert(mode.id.clone()) {
                continue;
            }
            mode.name = mode.name.trim().to_owned();
            if mode.name.is_empty() {
                mode.name = mode.id.clone();
            }
            mode.description = mode.description.trim().to_owned();
            mode.mcp_servers.normalize();
            mode.skills.normalize();
            mode.tools.normalize();
            match builtins.iter_mut().find(|builtin| builtin.id == mode.id) {
                Some(builtin) => *builtin = mode,
                None => custom.push(mode),
            }
        }
        custom.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        builtins.extend(custom);
        self.modes = builtins;

        let active = self.active_mode.trim();
        if !self.modes.iter().any(|m| m.id == active) {
            self.active_mode = DEFAULT_MODE_ID.to_owned();
        } else if self.active_mode != active {
            self.active_mode = active.to_owned();
        }
        let valid_ids: BTreeSet<&str> = self.modes.iter().map(|m| m.id.as_str()).collect();
        self.workspace_modes
            .retain(|k, v| !k.trim().is_empty() && valid_ids.contains(v.as_str()));
    }

    pub fn active(&self) -> &ModeConfig {
        self.modes
            .iter()
            .find(|m| m.id == self.active_mode)
            .or_else(|| self.modes.iter().find(|m| m.id == DEFAULT_MODE_ID))
            .expect("ModesStore always contains the built-in code mode")
    }

    pub fn active_for_workspace(&self, workspace: Option<&Path>) -> &ModeConfig {
        if let Some(ws) = workspace {
            let key = normalize_workspace_key(ws);
            // A session worktree lives inside the repository's .git directory
            // and keeps the mode of the repository it came from.
            let repository = key
                .split_once("/.git/desktop-worktrees/")
                .map(|(root, _)| root);
            let mode_id = self
                .workspace_modes
                .get(&key)
                .or_else(|| self.workspace_modes.get(repository?));
            if let Some(mode_id) = mode_id {
                if let Some(mode) = self.get(mode_id) {
                    return mode;
                }
            }
        }
        self.active()
    }

    pub fn active_id_for_workspace(&self, workspace: Option<&Path>) -> &str {
        self.active_for_workspace(workspace).id.as_str()
    }

    pub fn get(&self, id: &str) -> Option<&ModeConfig> {
        self.modes.iter().find(|m| m.id == id)
    }

    pub fn find(&self, query: &str) -> Option<&ModeConfig> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        self.modes
            .iter()
            .find(|m| m.id.eq_ignore_ascii_case(q))
            .or_else(|| self.modes.iter().find(|m| m.name.eq_ignore_ascii_case(q)))
    }
}

/// Generate a clean mode ID from a display name.
pub fn slugify_id(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_dash = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Load modes from `<data dir>/config/modes.json`.
/// Missing, unreadable, or malformed files fall back cleanly to the default
/// `code` mode.
pub fn load(data_dir: &Path) -> ModesStore {
    let path = crate::data_layout::DataLayout::from_root(data_dir).config_file(FILE_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ModesStore::default(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Ignoring unreadable modes config");
            return ModesStore::default();
        }
    };
    let mut store: ModesStore = match serde_json::from_str(&text) {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Ignoring invalid modes config");
            return ModesStore::default();
        }
    };
    store.normalize();
    store
}

/// Atomically persist modes to `<data dir>/config/modes.json`.
pub fn save(data_dir: &Path, store: &ModesStore) -> Result<()> {
    let mut normalized = store.clone();
    normalized.normalize();
    let layout = crate::data_layout::DataLayout::from_root(data_dir);
    std::fs::create_dir_all(layout.config_root())
        .with_context(|| format!("Creating {}", layout.config_root().display()))?;
    let path = layout.config_file(FILE_NAME);
    let mut bytes = serde_json::to_vec_pretty(&normalized)?;
    bytes.push(b'\n');
    use std::io::Write;
    let mut staged = tempfile::NamedTempFile::new_in(layout.config_root())?;
    staged.write_all(&bytes)?;
    staged.as_file().sync_all()?;
    staged
        .persist(&path)
        .map_err(|e| e.error)
        .with_context(|| format!("Writing {}", path.display()))?;
    Ok(())
}

pub fn active_mode(data_dir: &Path) -> ModeConfig {
    active_mode_for_workspace(data_dir, None)
}

pub fn active_mode_id(data_dir: &Path) -> String {
    active_mode_id_for_workspace(data_dir, None)
}

pub fn active_mode_for_workspace(data_dir: &Path, workspace: Option<&Path>) -> ModeConfig {
    load(data_dir).active_for_workspace(workspace).clone()
}

pub fn active_mode_id_for_workspace(data_dir: &Path, workspace: Option<&Path>) -> String {
    load(data_dir).active_id_for_workspace(workspace).to_owned()
}

pub fn set_active_mode(data_dir: &Path, query: &str) -> Result<ModeConfig> {
    let mut store = load(data_dir);
    let found = store
        .find(query)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Unknown mode {query:?}"))?;
    store.active_mode = found.id.clone();
    save(data_dir, &store)?;
    Ok(found)
}

pub fn set_workspace_mode(data_dir: &Path, workspace: &Path, query: &str) -> Result<ModeConfig> {
    let mut store = load(data_dir);
    let found = store
        .find(query)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Unknown mode {query:?}"))?;
    let key = normalize_workspace_key(workspace);
    store.workspace_modes.insert(key, found.id.clone());
    save(data_dir, &store)?;
    Ok(found)
}

/// Whether `server_id` is enabled under `mode` given its global `config_enabled` flag.
pub fn effective_mcp_enabled(mode: &ModeConfig, server_id: &str, config_enabled: bool) -> bool {
    match &mode.mcp_servers {
        ResourceFilter::All => config_enabled,
        ResourceFilter::Selected { .. } => mode.mcp_servers.allows_mcp_server(server_id),
    }
}

/// Enable or disable one MCP server strictly within `workspace`'s active mode
/// (without mutating global `mcp-servers.json` or other modes).
pub fn set_mode_mcp_enabled(
    data_dir: &Path,
    workspace: &Path,
    server_id: &str,
    enabled: bool,
    currently_enabled_servers: &[String],
) -> Result<ModeConfig> {
    let mut store = load(data_dir);
    let active_id = store.active_id_for_workspace(Some(workspace)).to_owned();
    let mode = store
        .modes
        .iter_mut()
        .find(|m| m.id == active_id)
        .expect("ModesStore always contains active mode");
    let mut selected: BTreeSet<String> = match &mode.mcp_servers {
        ResourceFilter::All => currently_enabled_servers.iter().cloned().collect(),
        ResourceFilter::Selected { items } => items.iter().cloned().collect(),
    };
    let target_norm = normalize_name(server_id);
    if enabled {
        if !selected.iter().any(|s| normalize_name(s) == target_norm) {
            selected.insert(server_id.to_owned());
        }
    } else {
        selected.retain(|s| normalize_name(s) != target_norm);
    }
    mode.mcp_servers = ResourceFilter::selected(selected);
    let updated = mode.clone();
    save(data_dir, &store)?;
    Ok(updated)
}

/// Enable or disable one skill strictly within `workspace`'s active mode
/// (without affecting other modes).
pub fn set_mode_skill_enabled(
    data_dir: &Path,
    workspace: &Path,
    skill_name: &str,
    enabled: bool,
    currently_enabled_skills: &[String],
) -> Result<ModeConfig> {
    let mut store = load(data_dir);
    let active_id = store.active_id_for_workspace(Some(workspace)).to_owned();
    let mode = store
        .modes
        .iter_mut()
        .find(|m| m.id == active_id)
        .expect("ModesStore always contains active mode");
    let mut selected: BTreeSet<String> = match &mode.skills {
        ResourceFilter::All => currently_enabled_skills.iter().cloned().collect(),
        ResourceFilter::Selected { items } => items.iter().cloned().collect(),
    };
    if enabled {
        selected.insert(skill_name.to_owned());
    } else {
        selected.remove(skill_name);
    }
    mode.skills = ResourceFilter::selected(selected);
    let updated = mode.clone();
    save(data_dir, &store)?;
    Ok(updated)
}

/// Add a tool to, or remove it from, the tool list of `workspace`'s active
/// mode. A mode without its own list follows the global tool settings, which
/// the caller changes instead.
pub fn set_mode_tool_enabled(
    data_dir: &Path,
    workspace: &Path,
    tool: &str,
    enabled: bool,
) -> Result<ModeConfig> {
    let mut store = load(data_dir);
    let active_id = store.active_id_for_workspace(Some(workspace)).to_owned();
    let mode = store
        .modes
        .iter_mut()
        .find(|m| m.id == active_id)
        .expect("ModesStore always contains active mode");
    let ResourceFilter::Selected { items } = &mut mode.tools else {
        bail!("Mode '{active_id}' follows the global tool settings");
    };
    if tool == crate::services::customization::FILE_EDIT_TOOL_NAME {
        items.retain(|item| {
            item != tool && !crate::services::customization::is_file_edit_member(item)
        });
    } else {
        items.retain(|item| item != tool);
    }
    if enabled {
        items.push(tool.to_owned());
    }
    mode.tools.normalize();
    let updated = mode.clone();
    save(data_dir, &store)?;
    Ok(updated)
}

pub fn upsert_mode(data_dir: &Path, mut mode: ModeConfig) -> Result<ModeConfig> {
    mode.name = mode.name.trim().to_owned();
    ensure!(!mode.name.is_empty(), "Mode name cannot be empty");
    mode.id = if mode.id.trim().is_empty() {
        slugify_id(&mode.name)
    } else {
        slugify_id(&mode.id)
    };
    ensure!(
        !mode.id.is_empty(),
        "Mode ID must contain at least one letter or digit"
    );
    mode.description = mode.description.trim().to_owned();
    mode.mcp_servers.normalize();
    mode.skills.normalize();
    mode.tools.normalize();

    let mut store = load(data_dir);
    if let Some(existing) = store.modes.iter_mut().find(|m| m.id == mode.id) {
        *existing = mode.clone();
    } else {
        store.modes.push(mode.clone());
    }
    save(data_dir, &store)?;
    Ok(mode)
}

pub fn delete_mode(data_dir: &Path, id: &str) -> Result<()> {
    let id = id.trim();
    let mut store = load(data_dir);
    if store.get(id).is_some_and(ModeConfig::is_builtin) {
        bail!("Cannot delete built-in '{id}' mode");
    }
    let before = store.modes.len();
    store.modes.retain(|m| m.id != id);
    ensure!(store.modes.len() < before, "Unknown mode {id:?}");
    if store.active_mode == id {
        store.active_mode = DEFAULT_MODE_ID.to_owned();
    }
    save(data_dir, &store)
}

/// Effective MCP state for `server` under `mode` and stored global `states`.
pub fn effective_mcp_state(
    mode: &ModeConfig,
    stored: &BTreeMap<String, McpState>,
    server: &str,
) -> McpState {
    match &mode.mcp_servers {
        ResourceFilter::All => mcp_states::effective(stored, server),
        ResourceFilter::Selected { .. } => {
            if mode.mcp_servers.allows_mcp_server(server) {
                match mcp_states::effective(stored, server) {
                    McpState::Off => McpState::User,
                    state => state,
                }
            } else {
                McpState::Off
            }
        }
    }
}

/// Build an effective MCP state map for a set of discovered MCP tool names,
/// applying the active mode on top of global `mcp-states.json`.
pub fn effective_mcp_states_for_tools<'a>(
    data_dir: &Path,
    tool_names: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, McpState> {
    effective_mcp_states_for_tools_in_workspace(data_dir, None, tool_names)
}

/// Build an effective MCP state map for a set of discovered MCP tool names,
/// applying the active mode for `workspace` on top of global `mcp-states.json`.
pub fn effective_mcp_states_for_tools_in_workspace<'a>(
    data_dir: &Path,
    workspace: Option<&Path>,
    tool_names: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, McpState> {
    let stored = mcp_states::load(data_dir);
    let mode = active_mode_for_workspace(data_dir, workspace);
    if mode.mcp_servers.is_all() {
        return stored;
    }
    let mut servers: BTreeSet<String> = stored.keys().cloned().collect();
    for tool in tool_names {
        if let Some(server) = mcp_states::server_of(tool) {
            servers.insert(server.to_owned());
        }
    }
    servers
        .into_iter()
        .map(|server| {
            let state = effective_mcp_state(&mode, &stored, &server);
            (server, state)
        })
        .collect()
}

/// Effective skill state for `name` under `mode` and stored global `states`.
pub fn effective_skill_state(
    mode: &ModeConfig,
    stored: &BTreeMap<String, SkillState>,
    name: &str,
    bundled: bool,
) -> SkillState {
    match &mode.skills {
        ResourceFilter::All => skill_states::effective_in(stored, name, bundled),
        ResourceFilter::Selected { .. } => {
            if mode.skills.allows_exact(name) {
                match skill_states::effective_in(stored, name, bundled) {
                    SkillState::Off => SkillState::User,
                    state => state,
                }
            } else {
                SkillState::Off
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_is_code_with_all_resources() {
        let dir = tempfile::tempdir().unwrap();
        let store = load(dir.path());
        assert_eq!(store.active_mode, "code");
        let ids: Vec<_> = store.modes.iter().map(|mode| mode.id.as_str()).collect();
        assert_eq!(ids, ["code", "bash", "pi"]);
        assert_eq!(store.active().id, "code");
        assert!(store.active().is_builtin());
        assert!(store.active().mcp_servers.is_all());
        assert!(store.active().skills.is_all());
        assert!(store.active().tools.is_all());
        assert!(store.active().tool_guidance().is_none());
    }

    #[test]
    fn create_switch_edit_and_delete_custom_mode() {
        let dir = tempfile::tempdir().unwrap();
        let created = upsert_mode(
            dir.path(),
            ModeConfig {
                id: String::new(),
                name: "Research Mode".into(),
                description: "Docs and web only".into(),
                mcp_servers: ResourceFilter::selected(["github".into()]),
                skills: ResourceFilter::selected(["deep-research".into(), "docx".into()]),
                tools: ResourceFilter::All,
            },
        )
        .unwrap();
        assert_eq!(created.id, "research-mode");

        let switched = set_active_mode(dir.path(), "research-mode").unwrap();
        assert_eq!(switched.id, "research-mode");
        assert_eq!(active_mode_id(dir.path()), "research-mode");

        // Built-in code mode cannot be deleted.
        for id in ["code", "bash", "pi"] {
            assert!(delete_mode(dir.path(), id).is_err());
        }

        // Deleting active custom mode falls back to code.
        delete_mode(dir.path(), "research-mode").unwrap();
        assert_eq!(active_mode_id(dir.path()), "code");
        assert_eq!(load(dir.path()).modes.len(), 3);
    }

    #[test]
    fn effective_mcp_and_skill_states_respect_selected_filter() {
        let mode = ModeConfig {
            id: "focus".into(),
            name: "Focus".into(),
            description: String::new(),
            mcp_servers: ResourceFilter::selected(["my.server".into()]),
            skills: ResourceFilter::selected(["docx".into()]),
            tools: ResourceFilter::All,
        };
        let mut mcp_stored = BTreeMap::new();
        mcp_stored.insert("my.server".into(), McpState::OnDemand);
        mcp_stored.insert("other".into(), McpState::User);
        // Normalized server name matches too ('.' -> '_').
        assert_eq!(
            effective_mcp_state(&mode, &mcp_stored, "my_server"),
            McpState::OnDemand
        );
        assert_eq!(effective_mcp_state(&mode, &mcp_stored, "other"), McpState::Off);
        assert_eq!(
            effective_mcp_state(&mode, &mcp_stored, "unlisted"),
            McpState::Off
        );

        let mut skill_stored = BTreeMap::new();
        skill_stored.insert("docx".into(), SkillState::Off);
        skill_stored.insert("simplify".into(), SkillState::User);
        assert_eq!(
            effective_skill_state(&mode, &skill_stored, "docx", true),
            SkillState::User
        );
        assert_eq!(
            effective_skill_state(&mode, &skill_stored, "simplify", false),
            SkillState::Off
        );
    }

    #[test]
    fn active_mode_filters_discovered_skills_and_mcp_tool_states() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let workspace = dir.path().join("workspace");
        let skills_dir = workspace.join(".claude").join("skills");
        std::fs::create_dir_all(skills_dir.join("alpha")).unwrap();
        std::fs::create_dir_all(skills_dir.join("beta")).unwrap();
        std::fs::write(
            skills_dir.join("alpha").join("SKILL.md"),
            "---\nname: alpha\ndescription: Alpha skill\n---\nDo alpha\n",
        )
        .unwrap();
        std::fs::write(
            skills_dir.join("beta").join("SKILL.md"),
            "---\nname: beta\ndescription: Beta skill\n---\nDo beta\n",
        )
        .unwrap();

        // Default code mode exposes both workspace skills.
        let discovered_default = crate::skills::discovery::discover(&data, &workspace).unwrap();
        assert!(discovered_default.contains_key("alpha"));
        assert!(discovered_default.contains_key("beta"));

        // Create and activate a mode that enables only skill `alpha` and MCP `gh`.
        upsert_mode(
            &data,
            ModeConfig {
                id: "focused".into(),
                name: "Focused".into(),
                description: String::new(),
                mcp_servers: ResourceFilter::selected(["gh".into()]),
                skills: ResourceFilter::selected(["alpha".into()]),
                tools: ResourceFilter::All,
            },
        )
        .unwrap();
        set_active_mode(&data, "focused").unwrap();

        let discovered_focused = crate::skills::discovery::discover(&data, &workspace).unwrap();
        assert!(discovered_focused.contains_key("alpha"));
        assert!(!discovered_focused.contains_key("beta"));

        let mcp_states = effective_mcp_states_for_tools(
            &data,
            ["mcp__gh__list_issues", "mcp__fs__read_file"],
        );
        assert_eq!(
            crate::mcp::states::effective(&mcp_states, "gh"),
            McpState::User
        );
        assert_eq!(
            crate::mcp::states::effective(&mcp_states, "fs"),
            McpState::Off
        );
    }

    #[test]
    fn remembers_mode_independently_per_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let project_a = dir.path().join("project-a");
        let project_b = dir.path().join("project-b");
        std::fs::create_dir_all(&project_a).unwrap();
        std::fs::create_dir_all(&project_b).unwrap();

        upsert_mode(
            &data,
            ModeConfig {
                id: "research".into(),
                name: "Research".into(),
                description: String::new(),
                mcp_servers: ResourceFilter::selected(["gh".into()]),
                skills: ResourceFilter::selected(["alpha".into()]),
                tools: ResourceFilter::All,
            },
        )
        .unwrap();

        // Both projects default to `code`.
        assert_eq!(active_mode_id_for_workspace(&data, Some(&project_a)), "code");
        assert_eq!(active_mode_id_for_workspace(&data, Some(&project_b)), "code");

        // Switch project A to `research`; project B stays `code`.
        set_workspace_mode(&data, &project_a, "research").unwrap();
        assert_eq!(
            active_mode_id_for_workspace(&data, Some(&project_a)),
            "research"
        );
        assert_eq!(active_mode_id_for_workspace(&data, Some(&project_b)), "code");

        // Deleting `research` resets project A cleanly back to `code`.
        delete_mode(&data, "research").unwrap();
        assert_eq!(active_mode_id_for_workspace(&data, Some(&project_a)), "code");
    }

    #[test]
    fn disabling_mcp_or_skill_in_code_mode_is_isolated_from_android_mode() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let proj_code = dir.path().join("proj-code");
        let proj_android = dir.path().join("proj-android");
        std::fs::create_dir_all(&proj_code).unwrap();
        std::fs::create_dir_all(&proj_android).unwrap();

        upsert_mode(
            &data,
            ModeConfig {
                id: "android".into(),
                name: "Android".into(),
                description: "Android dev".into(),
                mcp_servers: ResourceFilter::selected(["mobile-mcp".into()]),
                skills: ResourceFilter::selected(["android-skill".into()]),
                tools: ResourceFilter::All,
            },
        )
        .unwrap();
        set_workspace_mode(&data, &proj_android, "android").unwrap();

        // Disable mobile-mcp and android-skill while in `code` mode.
        set_mode_mcp_enabled(
            &data,
            &proj_code,
            "mobile-mcp",
            false,
            &["mobile-mcp".into(), "github".into()],
        )
        .unwrap();
        set_mode_skill_enabled(
            &data,
            &proj_code,
            "android-skill",
            false,
            &["android-skill".into(), "codegraph".into()],
        )
        .unwrap();

        let code_mode = active_mode_for_workspace(&data, Some(&proj_code));
        let android_mode = active_mode_for_workspace(&data, Some(&proj_android));

        assert!(!effective_mcp_enabled(&code_mode, "mobile-mcp", true));
        assert!(effective_mcp_enabled(&code_mode, "github", true));
        // Even if global config_enabled were false, android mode still enables mobile-mcp.
        assert!(effective_mcp_enabled(&android_mode, "mobile-mcp", false));
        assert!(!effective_mcp_enabled(&android_mode, "github", true));

        let skill_states = BTreeMap::new();
        assert_eq!(
            effective_skill_state(&code_mode, &skill_states, "android-skill", false),
            SkillState::Off
        );
        assert_eq!(
            effective_skill_state(&android_mode, &skill_states, "android-skill", false),
            SkillState::User
        );
    }

    #[test]
    fn builtin_tool_modes_survive_edits_and_files_without_a_tool_list() {
        let dir = tempfile::tempdir().unwrap();
        let layout = crate::data_layout::DataLayout::from_root(dir.path());
        std::fs::create_dir_all(layout.config_root()).unwrap();
        // Written before modes had tools: the mode inherits, and the built-in
        // modes appear beside it.
        std::fs::write(
            layout.config_file(FILE_NAME),
            r#"{"active_mode":"old","modes":[{"id":"old","name":"Old"}]}"#,
        )
        .unwrap();
        let store = load(dir.path());
        assert!(store.active().tools.is_all());
        assert_eq!(
            store.get("bash").unwrap().tools,
            ResourceFilter::selected(["Bash".into()])
        );
        let pi = store.get("pi").unwrap().clone();
        assert_eq!(
            pi.tools.selected_items().unwrap(),
            ["Bash", "Edit", "Read", "Write"]
        );
        assert!(!pi.mcp_servers.allows_mcp_server("gh") && !pi.skills.allows_exact("docx"));

        let workspace = dir.path().join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        assert!(set_mode_tool_enabled(dir.path(), &workspace, "Grep", true).is_err());
        set_workspace_mode(dir.path(), &workspace, "pi").unwrap();
        set_mode_tool_enabled(dir.path(), &workspace, "Grep", true).unwrap();
        set_mode_tool_enabled(dir.path(), &workspace, "Write", false).unwrap();
        let edited = active_mode_for_workspace(dir.path(), Some(&workspace));
        assert_eq!(
            edited.tools.selected_items().unwrap(),
            ["Bash", "Edit", "Grep", "Read"]
        );
        assert!(edited
            .tool_guidance()
            .unwrap()
            .contains("Bash, Grep, Read, file editing (only the tools offered with this request)"));
        // A session worktree of the repository keeps its mode.
        let worktree = workspace.join(".git/desktop-worktrees/task");
        std::fs::create_dir_all(&worktree).unwrap();
        assert_eq!(active_mode_id_for_workspace(dir.path(), Some(&worktree)), "pi");
    }
}
