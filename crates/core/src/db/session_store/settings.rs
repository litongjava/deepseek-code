//! Session-local keys and their persisted value types. The shard supplies the session identity.
use super::{state, SessionRead, SessionWrite};
use crate::permissions::rules::PermissionAction;
use crate::super_agent::Role;
use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::HashMap,
    marker::PhantomData,
    path::{Path, PathBuf},
};

pub struct Setting<T> {
    pub(super) name: Cow<'static, str>,
    pub(super) legacy: Option<String>,
    value: PhantomData<fn() -> T>,
}
impl<T> Setting<T> {
    pub(crate) const fn new(name: &'static str) -> Self {
        Self {
            name: Cow::Borrowed(name),
            legacy: None,
            value: PhantomData,
        }
    }
    pub(crate) fn memory_receipt(key: String) -> Self {
        Self {
            name: Cow::Owned(format!("memory.{key}")),
            legacy: None,
            value: PhantomData,
        }
    }
    pub(crate) fn write(&self, c: &rusqlite::Connection, value: &T) -> Result<()>
    where
        T: Serialize,
    {
        state::set_local(c, &self.name, &serde_json::to_string(value)?)
    }
    fn workspace(name: &str, workspace: &Path) -> Self {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(workspace.as_os_str().as_encoded_bytes());
        Self {
            name: Cow::Owned(format!("{name}.{digest:x}")),
            legacy: Some(if name.ends_with(".rejected") {
                format!("{}:rejected", workspace.display())
            } else {
                workspace.display().to_string()
            }),
            value: PhantomData,
        }
    }
    pub(crate) fn read(&self, c: &rusqlite::Connection) -> Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        state::local(c, &self.name)?
            .map(|raw| Ok(serde_json::from_str(&raw)?))
            .transpose()
    }
}

impl SessionRead<'_> {
    pub fn setting<T: DeserializeOwned>(&self, key: Setting<T>) -> Result<Option<T>> {
        key.read(self.0)
    }
}
impl SessionWrite<'_> {
    pub fn setting<T: DeserializeOwned>(&self, key: Setting<T>) -> Result<Option<T>> {
        key.read(self.0)
    }
    pub fn set_setting<T: Serialize>(&self, key: Setting<T>, value: &T) -> Result<()> {
        key.write(self.0, value)
    }
    pub fn clear_setting<T>(&self, key: Setting<T>) -> Result<()> {
        self.0.execute(
            "DELETE FROM deepseek_code_peripheral_settings WHERE key=?1",
            [key.name.as_ref()],
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Off,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8")]
pub struct CompactPercent(u8);
impl TryFrom<u8> for CompactPercent {
    type Error = anyhow::Error;
    fn try_from(percent: u8) -> Result<Self> {
        ensure!(
            (10..=95).contains(&percent),
            "Autocompact threshold must be between 10 and 95 percent"
        );
        Ok(Self(percent))
    }
}
impl From<CompactPercent> for u8 {
    fn from(value: CompactPercent) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8")]
pub struct CompactMinPercent(u8);
impl TryFrom<u8> for CompactMinPercent {
    type Error = anyhow::Error;
    fn try_from(percent: u8) -> Result<Self> {
        ensure!(
            (1..=95).contains(&percent),
            "Compact minimum threshold must be between 1 and 95 percent"
        );
        Ok(Self(percent))
    }
}
impl From<CompactMinPercent> for u8 {
    fn from(value: CompactMinPercent) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliGoal {
    pub text: String,
    pub completed: bool,
    pub last_check: Option<String>,
}

/// Configured context windows of at least this many tokens use the large-window
/// defaults below.
pub const LARGE_CONTEXT_WINDOW: u64 = 1_000_000;

/// Default automatic compaction threshold: 80% of the window, leaving a fifth
/// for the next response and for summarization, e.g. 160k of a 200k window.
pub const DEFAULT_AUTOCOMPACT_PERCENT: u8 = 80;
/// Large windows compact at 45%, e.g. 450k of a 1M window.
pub const LARGE_WINDOW_AUTOCOMPACT_PERCENT: u8 = 45;

/// Default context percentage at which the model is reminded to queue compaction.
pub const DEFAULT_COMPACT_REMINDER_PERCENT: u8 = 60;
/// Large windows remind the model at 40%, e.g. 400k of a 1M window.
pub const LARGE_WINDOW_COMPACT_REMINDER_PERCENT: u8 = 40;
/// Default minimum context percentage required for model-initiated `CompactContext`.
pub const DEFAULT_COMPACT_MIN_PERCENT: u8 = 10;

fn is_large_window(window: u64) -> bool {
    window >= LARGE_CONTEXT_WINDOW
}

/// The default automatic compaction threshold in percent for this window.
pub fn default_autocompact_percent(window: u64) -> u8 {
    if is_large_window(window) {
        LARGE_WINDOW_AUTOCOMPACT_PERCENT
    } else {
        DEFAULT_AUTOCOMPACT_PERCENT
    }
}

/// Estimated history tokens at which the conversation is compacted by default.
pub fn default_autocompact_tokens(window: u64) -> Option<u64> {
    Some(window * u64::from(default_autocompact_percent(window)) / 100).filter(|tokens| *tokens > 0)
}

/// The default compaction reminder threshold in percent for this window.
pub fn default_compact_reminder_percent(window: u64) -> u8 {
    if is_large_window(window) {
        LARGE_WINDOW_COMPACT_REMINDER_PERCENT
    } else {
        DEFAULT_COMPACT_REMINDER_PERCENT
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub effort: Option<Effort>,
    pub autocompact_percent: Option<CompactPercent>,
    pub autocompact_off: bool,
    pub compact_reminder_percent: Option<CompactPercent>,
    pub compact_min_percent: Option<CompactMinPercent>,
    pub goal: Option<CliGoal>,
}

impl Preferences {
    /// Estimated history tokens at which the conversation is automatically compacted.
    pub fn autocompact_tokens(&self, window: u64) -> Option<u64> {
        if window == 0 {
            return None;
        }
        match self.autocompact_percent {
            Some(percent) => Some(window * u64::from(u8::from(percent)) / 100),
            None if self.autocompact_off => None,
            None => default_autocompact_tokens(window),
        }
    }

    /// Context percentage at which the model is reminded to call CompactContext.
    pub fn compact_reminder_percent(&self, window: u64) -> u8 {
        self.compact_reminder_percent
            .map(u8::from)
            .unwrap_or_else(|| default_compact_reminder_percent(window))
    }

    /// Minimum context percentage required for model-initiated CompactContext.
    pub fn compact_min_percent(&self) -> u8 {
        self.compact_min_percent
            .map(u8::from)
            .unwrap_or(DEFAULT_COMPACT_MIN_PERCENT)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Display {
    pub theme: String,
    pub color: String,
    pub focus: bool,
    pub output_style: String,
    pub statusline: Option<String>,
    pub tui: String,
    pub diff_panel: bool,
    pub diff_staged: bool,
}
impl Default for Display {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            color: "default".into(),
            focus: false,
            output_style: "default".into(),
            statusline: None,
            tui: "default".into(),
            diff_panel: false,
            diff_staged: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Editor {
    pub port: u16,
    pub workspace: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Microcompact {
    pub through: usize,
    #[serde(default)]
    pub cleared_results: usize,
    pub boundary: String,
}

impl Microcompact {
    pub fn for_boundary(boundary: impl Into<String>) -> Self {
        Self {
            through: 0,
            cleared_results: 0,
            boundary: boundary.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnteredWorktree {
    pub created: bool,
}

/// Keep only the CLI's accounting allowlist. Prompt and transport fields are dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalized_usage: Option<crate::request_usage::RequestTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_boundary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<serde_json::Value>,
}

pub(crate) const MODEL_REQUEST_OPTIONS: Setting<
    crate::native_engine::engine_core::SessionRequestOptions,
> = Setting::new("model.request_options");
pub const SESSION_ORIGIN: Setting<crate::prompt::SessionOrigin> = Setting::new("session.origin");
pub const PREFERENCES: Setting<Preferences> = Setting::new("cli.session");
pub(crate) const ROUTER_POLICY: Setting<crate::permissions::manager::RouterPolicy> =
    Setting::new("super-agent.router-policy");
pub const PERMISSIONS: Setting<HashMap<String, PermissionAction>> = Setting::new("cli.permissions");
pub const DISPLAY: Setting<Display> = Setting::new("cli.display");
pub const EDITOR: Setting<Editor> = Setting::new("cli.ide");
pub const LIVE_REQUESTS: Setting<Vec<LiveRequest>> = Setting::new("cli.live-requests");
pub const RESTART_REQUEST: Setting<crate::services::restart_requests::Request> = Setting::new("cli.restart-request");
pub const EXTRA_SYSTEM_PROMPT: Setting<String> = Setting::new("cli.extra-system-prompt");
pub const MICROCOMPACT: Setting<Microcompact> = Setting::new("microcompact");
pub const SESSION_START_CONTEXT: Setting<String> = Setting::new("session-start-context");
pub(crate) const MISSING_COMMAND_NOTICES: Setting<std::collections::BTreeSet<String>> =
    Setting::new("shell.missing-command-notices");
pub const SEEN_INSTRUCTIONS: Setting<Vec<(PathBuf, String)>> =
    Setting::new("lifecycle-instructions");
pub const INSTRUCTIONS_BOUNDARY: Setting<String> = Setting::new("lifecycle-instructions.boundary");
pub const ROLE: Setting<Role> = Setting::new("super-agent.role");
/// Agent-tool fork provenance used by the engine's nested-fork check.
pub const AGENT_FORK_PARENT: Setting<String> = Setting::new("fork-of");
pub const AGENT_DESCRIPTION: Setting<String> = Setting::new("agent-description");
pub const CHILD_PROGRESS: Setting<serde_json::Map<String, serde_json::Value>> =
    Setting::new("delegation.progress");
pub const ENTERED_WORKTREE: Setting<EnteredWorktree> = Setting::new("entered-worktree");

pub fn accepted_configuration(workspace: &Path) -> Setting<Vec<Option<String>>> {
    Setting::workspace("lifecycle-config.accepted", workspace)
}
pub fn rejected_configuration(workspace: &Path) -> Setting<(Vec<Option<String>>, String)> {
    Setting::workspace("lifecycle-config.rejected", workspace)
}

pub(crate) const MEMORY_AGENT: Setting<String> = Setting::new("memory.agent-definition");
pub(crate) const MEMORY_SCOPE: Setting<(Option<String>, String)> = Setting::new("memory.scope");
pub(crate) const MEMORY_OWNER: Setting<(Option<String>, String)> =
    Setting::new("memory.private-owner");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_windows_use_earlier_compaction_defaults() {
        assert_eq!(default_autocompact_tokens(200_000), Some(160_000));
        assert_eq!(default_autocompact_tokens(999_999), Some(799_999));
        assert_eq!(default_autocompact_tokens(1_000_000), Some(450_000));
        assert_eq!(default_autocompact_tokens(0), None);
        assert_eq!(default_compact_reminder_percent(999_999), 60);
        assert_eq!(default_compact_reminder_percent(1_000_000), 40);
        let explicit = Preferences {
            autocompact_percent: Some(70.try_into().unwrap()),
            compact_reminder_percent: Some(50.try_into().unwrap()),
            ..Default::default()
        };
        assert_eq!(explicit.autocompact_tokens(1_000_000), Some(700_000));
        assert_eq!(explicit.compact_reminder_percent(1_000_000), 50);
        let off = Preferences {
            autocompact_off: true,
            ..Default::default()
        };
        assert_eq!(off.autocompact_tokens(1_000_000), None);
        assert_eq!(
            Preferences::default().compact_reminder_percent(1_000_000),
            40
        );
    }
}
