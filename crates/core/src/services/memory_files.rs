//! Host-bound project memories. Legacy SQLite remains an explicit archive, never
//! an implicit source for prompt context. No model argument can select a scope.
pub(crate) mod prompt;
mod rebind;
pub use rebind::rebind_session;
use super::{
    memory_maintenance::{Candidate, Scope, LIMIT},
    ServiceContext,
};
use crate::db::session_store::{settings, GlobalSetting, Projects, SessionDb};
use crate::memory::files::{profile, ExpectedVersion, FileMemoryStore, MemoryScope};
use crate::tools::apply_patch::{
    parse_patch, plan_patch, ParsedPatch, PatchInputs, PatchOperation, PlannedChange,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
pub(crate) use profile::{profile_path, read_profile};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub project_id: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Clone)]
pub struct FileMemory {
    pub context: ServiceContext,
    pub scope: MemoryScope,
    pub directory: PathBuf,
    session: Option<SessionDb>,
    private_owner: Option<String>,
    suspension: Option<String>,
}

const FILE_CONFIG: GlobalSetting<'static> = GlobalSetting::MachinePreference("memory.files.config");
const FILE_ACTIVE: GlobalSetting<'static> = GlobalSetting::MachinePreference("memory.files.active");

/// Read or initialize current machine preferences in the create-intent transaction.
pub(crate) fn activate_for_creation(
    tx: &rusqlite::Connection,
) -> Result<crate::memory::MemoryConfig> {
    let config = match FILE_CONFIG.read(tx)? {
        Some(config) => config,
        None => {
            let config = crate::memory::MemoryConfig::default();
            FILE_CONFIG.write_raw(tx, &serde_json::to_string(&config)?)?;
            config
        }
    };
    if !FILE_ACTIVE.read::<bool>(tx)?.unwrap_or(false) {
        FILE_ACTIVE.write_raw(tx, "true")?;
    }
    Ok(config)
}

/// The directory database owns file-mode preferences.
pub fn config(context: &ServiceContext) -> Result<crate::memory::MemoryConfig> {
    let key = FILE_CONFIG;
    if let Some(config) = context.global_setting(key)? {
        return Ok(config);
    }
    context
        .db
        .global()
        .initialize_setting(key, &crate::memory::MemoryConfig::default())
}

pub fn initialize_global_index(context: &ServiceContext) -> Result<()> {
    if config(context)?.global_enabled {
        let root = context.paths.data_dir.canonicalize()?;
        let dir = crate::data_layout::DataLayout::from_root(&root).memory_files().join("global");
        crate::memory::files::ensure_empty_index(&root, &dir)?;
    }
    Ok(())
}

/// Bootstrap only the resident files; opening a writable catalog would also run recovery.
pub fn initialize_startup_indexes(context: &ServiceContext, shard: &SessionDb) -> Result<()> {
    let root = context.paths.data_dir.canonicalize()?;
    if super::session_messages::execution_active(&root, shard.incarnation())?
        || super::background_sessions::executing_in(&root, shard.id())?.iter().any(|job| {
            matches!(job.status.as_str(), "starting" | "running" | "unresponsive")
        })
    {
        return Ok(());
    }
    initialize_global_index(context)?;
    let config = config(context)?;
    if config.profile_enabled {
        let path = profile_path(&root);
        if let Err(error) = crate::memory::files::ensure_empty_index(&root, path.parent().unwrap())
        {
            tracing::warn!(%error, "Could not initialize profile memory");
        }
    }
    if config.project_enabled {
        let project = FileMemory::from_session(context, shard.clone(), None)?;
        if project.suspension.is_none() {
            crate::memory::files::ensure_empty_index(&root, &project.directory)?;
        }
    }
    if config.session_enabled {
        crate::memory::files::ensure_empty_index(&root, &shard.memory_directory())?;
    }
    Ok(())
}

pub fn save_config(context: &ServiceContext, config: &crate::memory::MemoryConfig) -> Result<()> {
    config.validate()?;
    context.save_global_setting(
        GlobalSetting::MachinePreference("memory.files.config"),
        config,
    )
}

/// Bind shared memory to the session's agent team, never a model-supplied name.
fn team_directory(data: &Path, session: &str) -> Result<Option<PathBuf>> {
    let Some(team) = super::teams::team_for_session(data, session)? else {
        return Ok(None);
    };
    let name = super::teams::sanitize_name(&team.name);
    ensure!(!name.is_empty() && name == team.name, "Invalid team name");
    Ok(Some(data.canonicalize()?.join("data/memory/teams").join(name)))
}

pub fn suspension_warning(context: &ServiceContext, id: &str) -> Result<Option<String>> {
    let shard = context.db.open_session(id)?;
    if shard.read(|r| r.setting(settings::MEMORY_SCOPE))?.is_none() {
        return Ok(None);
    }
    Ok(FileMemory::from_session(context, shard, None)?.suspension)
}

fn private_roots(roots: &[PathBuf]) -> bool {
    roots.is_empty()
        || (roots.len() == 1
            && dirs::home_dir()
                .is_some_and(|home| home.canonicalize().ok() == roots[0].canonicalize().ok()))
}

impl FileMemory {
    pub fn select(context: &ServiceContext, selection: &Selection) -> Result<Self> {
        ensure!(
            selection.project_id.is_some() ^ selection.session_id.is_some(),
            "Select exactly one memory project or session scope"
        );
        if let Some(session) = &selection.session_id {
            return Self::session(context, session);
        }
        let id = selection.project_id.as_deref().unwrap();
        let project = context.db.trusted_project(id)?;
        ensure!(
            !project.is_archived,
            "Archived project memory is unavailable"
        );
        let roots = project
            .folders
            .iter()
            .map(|f| PathBuf::from(&f.path))
            .collect::<Vec<_>>();
        ensure!(
            !(roots.len() == 1
                && dirs::home_dir()
                    .is_some_and(|h| roots[0].canonicalize().ok() == h.canonicalize().ok())),
            "Home memory requires a session scope"
        );
        Self::new(context, MemoryScope::project(&roots, true)?, None)
    }

    pub fn session(context: &ServiceContext, id: &str) -> Result<Self> {
        let shard = context.db.open_session(id)?;
        let memory = Self::from_session(context, shard, None)?;
        memory.require_project()?;
        Ok(memory)
    }

    fn require_project(&self) -> Result<()> {
        if let Some(warning) = &self.suspension {
            anyhow::bail!("{warning}");
        }
        Ok(())
    }

    pub(crate) fn from_session(
        context: &ServiceContext,
        shard: SessionDb,
        inherited: Option<&str>,
    ) -> Result<Self> {
        let (workspace, project, _) = shard.scoped_stores().engine_workspace(
            &context.paths.data_dir.join("data/workspaces"),
            shard.id(),
            None,
        )?;
        let project_id = project.as_ref().map(|p| p.id.clone());
        let workspace_roots: Vec<_> = project
            .iter()
            .flat_map(|p| &p.folders)
            .map(|f| PathBuf::from(&f.path))
            .collect();
        let private = private_roots(&workspace_roots);
        let selected = rebind::selected_root(&shard, &project_id)?;
        let roots = selected.as_ref().map(std::slice::from_ref).unwrap_or(&workspace_roots);
        let mut private_owner = None;
        let saved = shard.read(|r| r.setting(settings::MEMORY_SCOPE))?;
        let scope = if private {
            let saved = shard.read(|r| r.setting(settings::MEMORY_OWNER))?;
            let default_owner = if roots.is_empty() {
                workspace
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("Missing private workspace owner")?
            } else {
                shard.incarnation()
            };
            let owner = inherited
                .or_else(|| {
                    saved
                        .as_ref()
                        .filter(|(project, _)| project == &project_id)
                        .map(|(_, owner)| owner.as_str())
                })
                .unwrap_or(default_owner);
            private_owner = Some(owner.to_owned());
            MemoryScope::private(owner)?
        } else {
            let current = if let Some(path) = &selected {
                match rebind::target(path, &workspace_roots) {
                    Ok((_, scope)) => scope,
                    Err(error) => {
                        let reason = format!("selected directory {path:?} is unavailable: {error}");
                        return Self::paused(context, MemoryScope::project(&workspace_roots, true)?, shard, reason);
                    }
                }
            } else {
                MemoryScope::project(roots, true)?
            };
            match &saved {
                Some((id, key)) if id == &project_id => {
                    current.retain_directory_binding(roots, key)?
                }
                _ => current,
            }
        };
        let binding = (project_id.clone(), scope.key().to_owned());
        if let Some((_, key)) = saved.as_ref().filter(|(id, key)| id == &project_id && key != scope.key()) {
            ensure!(!private && key.strip_prefix("v1-").is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())), "Invalid saved project memory binding");
            let previous = MemoryScope::saved_root(roots, key)
                .map(|p| format!("{p:?}"))
                .unwrap_or_else(|| key.clone());
            let reason = format!("saved scope {previous} no longer matches {roots:?}");
            return Self::paused(context, scope, shard, reason);
        }
        if saved.as_ref() != Some(&binding) {
            shard.write(|w| {
                if let Some((project, key)) = w.setting(settings::MEMORY_SCOPE)? {
                    ensure!(
                        project != project_id || key == scope.key(),
                        "Memory scope changed; explicitly rebind the session before using memory"
                    );
                }
                if let (Some(_), Some(owner)) = (inherited, &private_owner) {
                    w.set_setting(settings::MEMORY_OWNER, &(project_id.clone(), owner.clone()))?;
                }
                w.set_setting(settings::MEMORY_SCOPE, &binding)
            })?;
        }
        let mut memory = Self::new(context, scope, Some(shard))?;
        memory.private_owner = private_owner;
        Ok(memory)
    }

    fn paused(context: &ServiceContext, scope: MemoryScope, shard: SessionDb, reason: String) -> Result<Self> {
        let warning = format!("Project memory is paused: {reason}. You can continue this conversation without project memory. To explicitly rebind, preview: dcl memory files --session {} rebind --project-path <directory>", shard.id());
        let mut memory = Self::from_active_scope(context, scope, Some(shard))?;
        memory.suspension = Some(warning);
        Ok(memory)
    }

    /// Called only by the owned-child launcher, after it persists the child.
    pub fn child(&self, id: &str) -> Result<Self> {
        Self::from_session(
            &self.context,
            self.context.db.open_session(id)?,
            self.private_owner.as_deref(),
        )
    }

    /// CLI management uses an explicitly selected cwd, never arbitrary model text.
    pub fn workspace(context: &ServiceContext, root: &Path) -> Result<Self> {
        let home = dirs::home_dir();
        ensure!(
            home.as_ref()
                .is_none_or(|h| root.canonicalize().ok() != h.canonicalize().ok()),
            "Home memory requires --session; select a project directory otherwise"
        );
        Self::new(
            context,
            MemoryScope::project(&[root.to_path_buf()], true)?,
            None,
        )
    }

    fn new(
        context: &ServiceContext,
        scope: MemoryScope,
        session: Option<SessionDb>,
    ) -> Result<Self> {
        let memory = Self::from_active_scope(context, scope, session)?;
        // This changes service state only; old data and dream configuration stay.
        if !context
            .global_setting::<bool>(FILE_ACTIVE)?
            .unwrap_or(false)
        {
            context.save_global_setting(FILE_ACTIVE, &true)?;
        }
        Ok(memory)
    }

    fn from_active_scope(
        context: &ServiceContext,
        scope: MemoryScope,
        session: Option<SessionDb>,
    ) -> Result<Self> {
        let root = context.paths.data_dir.canonicalize()?;
        let directory = root
            .join("data/memory/projects")
            .join(scope.key())
            .join("memory");
        Ok(Self {
            context: context.clone(),
            scope,
            directory,
            session,
            private_owner: None,
            suspension: None,
        })
    }

    fn directories(
        &self,
        team: Option<&Path>,
        agent: Option<&str>,
        session: &Path,
    ) -> Result<Vec<(&'static str, PathBuf)>> {
        let root = self.context.paths.data_dir.canonicalize()?;
        let mut dirs = vec![(
            "global",
            crate::data_layout::DataLayout::from_root(&root)
                .memory_files()
                .join("global"),
        )];
        if let Some(team) = team {
            ensure!(team.is_absolute(), "Team memory directory must be absolute");
            dirs.push(("team", team.to_owned()));
        }
        if self.suspension.is_none() {
            dirs.push(("project", self.directory.clone()));
        }
        if let Some(agent) = agent.filter(|_| self.suspension.is_none()) {
            ensure!(
                !agent.is_empty()
                    && agent
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
                "Invalid memory agent definition"
            );
            dirs.push((
                "subagent",
                self.directory.parent().unwrap().join("agents").join(agent),
            ));
        }
        dirs.push(("session", session.to_owned()));
        Ok(dirs)
    }

    fn session_directories(&self) -> Result<Vec<(&'static str, PathBuf)>> {
        let Some(session) = &self.session else {
            return Ok(vec![("project", self.directory.clone())]);
        };
        let agent = session.read(|r| r.setting(settings::MEMORY_AGENT))?;
        self.directories(
            team_directory(&self.context.paths.data_dir, session.id())?.as_deref(),
            agent.as_deref(),
            &session.memory_directory(),
        )
    }

    fn maintenance_directories(&self) -> Result<Vec<(&'static str, PathBuf)>> {
        ensure!(self.active(), "Local file memory is disabled");
        let session = self
            .session
            .as_ref()
            .context("Memory maintenance requires a bound session")?;
        let cfg = config(&self.context)?;
        let team = if cfg.team_enabled {
            team_directory(&self.context.paths.data_dir, session.id()).unwrap_or_else(|error| {
                tracing::warn!(%error, "Skipping unavailable team memory binding");
                None
            })
        } else {
            None
        };
        let current = Self::from_session(&self.context, session.clone(), None)?;
        let mut dirs = current.directories(team.as_deref(), None, &session.memory_directory())?;
        dirs.retain(|(kind, _)| *kind != "project" || (self.suspension.is_none() && self.scope == current.scope));
        dirs.retain(|(kind, _)| match *kind {
            "global" => cfg.global_enabled,
            "team" => cfg.team_enabled,
            "project" => cfg.project_enabled,
            "session" => cfg.session_enabled,
            _ => false,
        });
        Ok(dirs)
    }

    pub(crate) fn overflow_scopes(&self) -> Result<Vec<Scope>> {
        let session = self
            .session
            .as_ref()
            .context("Memory maintenance requires a bound session")?;
        let _guard = session.hold_incarnation()?;
        let root = self.context.paths.data_dir.canonicalize()?;
        let mut scopes = Vec::new();
        for (kind, directory) in self.maintenance_directories()? {
            let entries = match FileMemoryStore::archive_entries(&root, &directory, LIMIT) {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!(kind, %error, "Skipping unavailable memory archive scope");
                    continue;
                }
            };
            if entries.len() > LIMIT {
                scopes.push(Scope {
                    kind: kind.into(),
                    directory,
                    candidates: entries
                        .into_iter()
                        .map(|e| Candidate {
                            filename: e.filename,
                            name: e.document.name,
                            description: e.document.description,
                            version: e.hash,
                        })
                        .collect(),
                });
            }
        }
        Ok(scopes)
    }

    pub(crate) fn archive_selected(
        &self,
        scope: &Scope,
        selected: &[usize],
        permit: &dyn Fn(&Path) -> bool,
    ) -> Result<usize> {
        let session = self
            .session
            .as_ref()
            .context("Memory maintenance requires a bound session")?;
        let _guard = session.hold_incarnation()?;
        let (kind, directory) = self
            .maintenance_directories()?
            .into_iter()
            .find(|(kind, dir)| *kind == scope.kind && dir == &scope.directory)
            .context("Memory archive scope is no longer enabled or bound")?;
        let batch = uuid::Uuid::new_v4();
        let archive = directory.join("archive");
        let destination = archive.join(batch.to_string());
        ensure!(
            permit(&directory.join("MEMORY.md")) && permit(&archive) && permit(&destination),
            "Memory archive path denied"
        );
        let selected = selected
            .iter()
            .map(|&i| {
                let e = scope
                    .candidates
                    .get(i)
                    .context("Invalid archive candidate index")?;
                ensure!(
                    crate::memory::files::valid_filename(&e.filename)
                        && permit(&directory.join(&e.filename))
                        && permit(&destination.join(&e.filename)),
                    "Memory archive candidate denied"
                );
                Ok((e.filename.as_str(), e.version.as_str()))
            })
            .collect::<Result<Vec<_>>>()?;
        let root = self.context.paths.data_dir.canonicalize()?;
        let store = if kind == "project" {
            FileMemoryStore::open(&root, &self.scope)?
        } else {
            FileMemoryStore::open_resident(&root, &directory, false)?
        };
        Ok(store.archive_overflow(&selected, LIMIT, batch)?)
    }

    pub fn active(&self) -> bool {
        // Prompt preferences do not disable managed file operations.
        self.context
            .global_setting::<bool>(GlobalSetting::MachinePreference("memory.files.active"))
            .is_ok_and(|active| active == Some(true))
    }

    fn validate_scope(&self) -> Result<()> {
        ensure!(self.active(), "Local file memory is disabled");
        self.require_project()?;
        if let Some(id) = &self.session {
            let current = Self::from_session(&self.context, id.clone(), None)?;
            current.require_project()?;
            ensure!(
                current.scope.key() == self.scope.key(),
                "Memory scope changed during the turn; restart the turn"
            );
        }
        Ok(())
    }

    pub fn store(&self, read_only: bool) -> Result<FileMemoryStore> {
        self.validate_scope()?;
        Ok(if read_only {
            FileMemoryStore::open_read_only(&self.context.paths.data_dir, &self.scope)?
        } else {
            FileMemoryStore::open(&self.context.paths.data_dir, &self.scope)?
        })
    }

    fn snapshot(&self) -> Result<crate::memory::files::Snapshot> {
        self.validate_scope()?;
        Ok(FileMemoryStore::project_snapshot(
            &self.context.paths.data_dir,
            &self.scope,
        )?)
    }

    pub fn repair_catalog(&self, confirmation: Option<&str>) -> Result<Value> {
        let snapshot = self.snapshot()?;
        let (proposed, token) = snapshot.repair_preview(self.scope.key())?;
        let changed = proposed != snapshot.index;
        if let Some(confirmation) = confirmation {
            ensure!(
                token == confirmation,
                "Catalog repair preview changed; preview again"
            );
            if changed {
                self.store(false)?
                    .confirm_repair(self.scope.key(), confirmation)?;
            }
            return Ok(json!({"applied":changed,"scope":self.scope.key()}));
        }
        Ok(
            json!({"scope":self.scope.key(),"changed":changed,"before":snapshot.index,"after":proposed,"confirmation":token}),
        )
    }

    pub fn listing(&self, query: &str) -> Result<Value> {
        let snapshot = self.snapshot()?;
        let items = snapshot.entries.iter().filter(|entry| query.is_empty() || relevance(&entry.document, query) > 0.0).map(|entry| json!({
            "id":entry.filename,"name":entry.document.name,"description":entry.document.description,"type":entry.document.kind,
            "content":String::from_utf8_lossy(&entry.bytes),"version":entry.hash
        })).collect::<Vec<_>>();
        let index = snapshot.index_context(&self.directory.join("MEMORY.md").to_string_lossy());
        Ok(
            json!({"schema_version":2,"scope":self.scope.key(),"directory":self.directory,"generation":snapshot.generation,"items":items,
            "index":snapshot.index,"version":snapshot.index_hash,"omitted":index.omitted,
            "diagnostics":snapshot.diagnostics.iter().map(|d|json!({"file":d.filename,"message":d.message})).collect::<Vec<_>>()}),
        )
    }

    pub fn put(&self, file: &str, content: &str, version: Option<&str>) -> Result<Value> {
        let expected = version
            .map(|v| ExpectedVersion::Hash(v.into()))
            .unwrap_or(ExpectedVersion::Absent);
        let store = self.store(false)?;
        let entry = store.put(file, content.as_bytes(), expected)?;
        let snapshot = store.snapshot()?;
        let index = snapshot.index_context(&self.directory.join("MEMORY.md").to_string_lossy());
        Ok(
            json!({"schema_version":2,"saved":true,"id":entry.filename,"version":entry.hash,"scope":self.scope.key(),"index_over_budget":index.truncated,"omitted":index.omitted}),
        )
    }

    pub fn delete(&self, file: &str, version: &str) -> Result<Value> {
        self.store(false)?
            .delete(file, ExpectedVersion::Hash(version.into()))?;
        Ok(json!({"schema_version":2,"deleted":file,"scope":self.scope.key()}))
    }

    /// Return a single legal managed filename, None for an unrelated target.
    /// Any attempt into the memory tree outside the current root fails closed.
    pub fn target(&self, tool: &str, input: &Value, cwd: &str) -> Result<Option<String>> {
        let mut paths = Vec::new();
        if tool == "ApplyPatch" {
            let patch = input["patch"].as_str().unwrap_or_default();
            for line in patch.lines() {
                for prefix in [
                    "*** Delete File: ",
                    "*** Add File: ",
                    "*** Update File: ",
                    "*** Move to: ",
                ] {
                    if let Some(p) = line.strip_prefix(prefix) {
                        paths.push(p);
                    }
                }
            }
        } else if matches!(
            tool,
            "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit"
        ) {
            if let Some(p) = input["file_path"]
                .as_str()
                .or(input["notebook_path"].as_str())
            {
                paths.push(p);
            }
        }
        let base = self
            .directory
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let directories = self.session_directories()?;
        let root = self.context.paths.data_dir.canonicalize()?;
        let profile = profile_path(&root);
        let profile_dir = profile.parent().unwrap();
        let sessions = self.context.paths.data_dir.join("data/sessions");
        let protected = |path: &Path| {
            path.starts_with(base)
                || directories.iter().any(|(_, dir)| path.starts_with(dir))
                || path
                    .strip_prefix(&sessions)
                    .is_ok_and(|tail| tail.iter().nth(1).is_some_and(|name| name == "memory"))
        };
        let mut managed = None;
        for raw in &paths {
            let path = Path::new(raw);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                Path::new(cwd).join(path)
            };
            let mut normalized = PathBuf::new();
            for c in absolute.components() {
                match c {
                    Component::ParentDir => {
                        normalized.pop();
                    }
                    Component::CurDir => {}
                    c => normalized.push(c.as_os_str()),
                }
            }
            // Resolve the nearest existing ancestor as well: a new filename
            // under an outside symlink alias must not bypass managed I/O.
            let resolved = resolve_memory_target(&absolute, 0)?;
            // A leaf link can resolve outside memory even when its parent is a managed alias.
            let real_parent = absolute
                .parent()
                .and_then(|parent| parent.canonicalize().ok());
            let profile_tail = profile_relative(&root, &absolute);
            if profile_tail.is_some()
                || profile_relative(&root, &normalized).is_some()
                || profile_relative(&root, &resolved).is_some()
                || real_parent
                    .as_deref()
                    .is_some_and(|parent| profile_relative(&root, parent).is_some())
            {
                ensure!(
                    config(&self.context)?.profile_enabled,
                    "Profile memory is disabled"
                );
                ensure!(
                    paths.len() == 1,
                    "Profile memory operations must target exactly one file"
                );
                if tool == "ApplyPatch" {
                    profile_patch(input)?;
                } else {
                    ensure!(
                        matches!(tool, "Read" | "Write" | "Edit" | "MultiEdit"),
                        "Profile memory accepts only single-file reads, creates and updates"
                    );
                }
                ensure!(
                    !absolute
                        .components()
                        .any(|c| matches!(c, Component::ParentDir)),
                    "Memory path traversal is forbidden"
                );
                ensure!(
                    absolute
                        .parent()
                        .is_some_and(|dir| dir.ends_with("memory/profile")),
                    "Use the host-selected profile directory"
                );
                let name = profile_tail
                    .and_then(Path::to_str)
                    .context("Use a file directly in the profile directory")?;
                ensure!(
                    name == "MEMORY.md" || crate::memory::files::valid_filename(name),
                    "Invalid profile filename"
                );
                return Ok(Some(
                    profile_dir
                        .join(name)
                        .to_str()
                        .context("Invalid profile path")?
                        .to_owned(),
                ));
            }
            if !protected(&normalized)
                && !protected(&resolved)
                && !real_parent.as_deref().is_some_and(protected)
            {
                continue;
            }
            ensure!(
                !absolute
                    .components()
                    .any(|c| matches!(c, Component::ParentDir)),
                "Memory path traversal is forbidden"
            );
            let (_, directory) = directories
                .iter()
                .find(|(_, dir)| {
                    normalized.parent().is_some_and(|parent| {
                        parent
                            .canonicalize()
                            .ok()
                            .zip(dir.canonicalize().ok())
                            .is_some_and(|(left, right)| left == right)
                            || dunce::simplified(parent) == dunce::simplified(dir)
                    })
                })
                .context("Only the current session's memory scopes are accessible")?;
            // The scope matched only after resolving links: the path reaches the
            // memory directory through a symbolic link alias, which is refused.
            ensure!(
                normalized
                    .parent()
                    .is_some_and(|parent| dunce::simplified(parent) == dunce::simplified(directory)),
                "Memory paths through symbolic links are forbidden"
            );
            let name = normalized
                .file_name()
                .and_then(|s| s.to_str())
                .context("Invalid memory filename")?;
            ensure!(
                name == "MEMORY.md" || super::super::memory::files::valid_filename(name),
                "Invalid memory filename"
            );
            managed = Some(
                if directory
                    .canonicalize()
                    .ok()
                    .zip(self.directory.canonicalize().ok())
                    .is_some_and(|(left, right)| left == right)
                    || directory == &self.directory
                {
                    name.to_owned()
                } else {
                    normalized
                        .to_str()
                        .context("Invalid memory path")?
                        .to_owned()
                },
            );
        }
        if managed.is_some() {
            ensure!(
                paths.len() == 1,
                "Memory patches must affect exactly one file; mixed patches are refused"
            );
            ensure!(
                matches!(tool, "Read" | "Write" | "Edit" | "ApplyPatch"),
                "Indexed memory accepts only single-file reads, whole-file writes, text replacements or exact deletion patches"
            );
            if tool == "ApplyPatch" {
                let lines = input["patch"]
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .collect::<Vec<_>>();
                ensure!(
                    lines.len() == 3
                        && lines[0] == "*** Begin Patch"
                        && lines[1].starts_with("*** Delete File: ")
                        && lines[2] == "*** End Patch",
                    "Memory ApplyPatch supports one exact Delete File only"
                );
                ensure!(
                    managed
                        .as_deref()
                        .and_then(|name| Path::new(name).file_name())
                        .is_none_or(|name| name != "MEMORY.md"),
                    "Delete a memory file, not its index"
                );
            }
        }
        Ok(managed)
    }

    pub fn tool(
        &self,
        tool: &str,
        input: &Value,
        filename: &str,
        read_only: bool,
    ) -> Result<Value> {
        ensure!(self.active(), "File memory is disabled");
        ensure!(
            tool == "Read" || !read_only,
            "Plan mode: memory is read-only"
        );
        let session = self
            .session
            .as_ref()
            .context("Model memory tools require a session")?;
        let _guard = session.hold_incarnation()?;
        let target = self.directory.join(filename);
        let filename = target
            .file_name()
            .and_then(|n| n.to_str())
            .context("Missing memory filename")?;
        ensure!(
            filename == "MEMORY.md" || crate::memory::files::valid_filename(filename),
            "Invalid memory filename"
        );
        let data = self.context.paths.data_dir.canonicalize()?;
        let mut directories = self.session_directories()?;
        let profile = profile_path(&data);
        directories.insert(0, ("profile", profile.parent().unwrap().to_owned()));
        let (scope, directory) = directories
            .iter()
            .find(|(scope, dir)| {
                if *scope == "profile" {
                    return target.parent() == Some(dir.as_path());
                }
                target.parent().is_some_and(|parent| {
                    parent
                        .canonicalize()
                        .ok()
                        .zip(dir.canonicalize().ok())
                        .is_some_and(|(left, right)| left == right)
                        || dunce::simplified(parent) == dunce::simplified(dir)
                })
            })
            .context("Memory scope changed")?;
        let root = &data;
        let is_profile = *scope == "profile";
        if is_profile {
            ensure!(
                config(&self.context)?.profile_enabled,
                "Profile memory is disabled"
            );
            ensure!(
                matches!(tool, "Read" | "Write" | "Edit" | "MultiEdit" | "ApplyPatch"),
                "Unsupported profile tool"
            );
        }
        let is_index = filename == "MEMORY.md";
        let current = Self::from_session(&self.context, session.clone(), None)?;
        if matches!(*scope, "project" | "subagent") {
            current.require_project()?;
            ensure!(self.scope == current.scope, "Memory scope changed during the turn");
        }
        let store = if tool == "Read" || is_profile {
            None
        } else if *scope == "project" {
            Some(self.store(false)?)
        } else {
            Some(FileMemoryStore::open_resident(root, directory, false)?)
        };
        let before = if is_profile {
            profile::read(root, filename)?
        } else {
            FileMemoryStore::read_resident_file(root, directory, filename)?
        };
        let receipt_key = format!(
            "read.{}.{}",
            crate::memory::files::content_hash(directory.as_os_str().as_encoded_bytes()),
            filename
        );
        if tool == "Read" {
            let bytes = before.context("Memory file not found")?;
            let text = std::str::from_utf8(&bytes)?;
            let offset = input["offset"].as_u64().unwrap_or(1).max(1) as usize;
            let count = input["limit"].as_u64().unwrap_or(usize::MAX as u64) as usize;
            let lines = text.lines().collect::<Vec<_>>();
            let shown = lines
                .iter()
                .enumerate()
                .skip(offset - 1)
                .take(count)
                .map(|(i, line)| format!("{}\t{}", i + 1, line))
                .collect::<Vec<_>>()
                .join("\n");
            let hash = crate::memory::files::content_hash(&bytes);
            if offset == 1 && count >= lines.len() {
                session.write(|w| {
                    w.set_setting(
                        settings::Setting::memory_receipt(receipt_key.clone()),
                        &hash,
                    )
                })?;
            }
            return Ok(json!({"success":true,"content":shown,"file_path":target,"version":hash}));
        }
        let expected = match &before {
            None => ExpectedVersion::Absent,
            Some(bytes) => {
                let seen = session
                    .read(|r| {
                        r.setting::<String>(settings::Setting::memory_receipt(receipt_key.clone()))
                    })?
                    .context("Read the complete memory file before modifying it")?;
                ensure!(
                    seen == crate::memory::files::content_hash(bytes),
                    "Memory changed since Read; read it again (Conflict)"
                );
                ExpectedVersion::Hash(seen)
            }
        };
        let text = if tool == "ApplyPatch" {
            if !is_profile {
                store
                    .context("Missing writable memory store")?
                    .delete(filename, expected)?;
                return Ok(json!({"success":true,"deleted":filename}));
            }
            let (patch, path) = profile_patch(input)?;
            let mut inputs = PatchInputs::new();
            if let Some(bytes) = before {
                ensure!(
                    !matches!(patch.operations.as_slice(), [PatchOperation::Add { .. }]),
                    "Profile file already exists; use Update File"
                );
                inputs.insert(path, bytes);
            }
            match plan_patch(&patch, &inputs)?.changes.pop() {
                Some(PlannedChange::Add { contents, .. })
                | Some(PlannedChange::Update {
                    new_contents: contents,
                    ..
                }) => String::from_utf8(contents)?,
                _ => unreachable!("profile_patch accepts only a single add or update"),
            }
        } else if tool == "Write" {
            input["content"]
                .as_str()
                .context("content required")?
                .to_owned()
        } else if is_profile {
            let mut text = String::from_utf8(before.context("Memory file not found")?)?;
            let edits = if tool == "MultiEdit" || !input["edits"].is_null() {
                ensure!(
                    input["old_string"].is_null() && input["new_string"].is_null(),
                    "Provide either edits or old_string/new_string, not both"
                );
                input["edits"]
                    .as_array()
                    .filter(|edits| !edits.is_empty())
                    .context("edits required")?
                    .as_slice()
            } else {
                std::slice::from_ref(input)
            };
            for edit in edits {
                text = crate::tools::text_edit::replace(
                    &text,
                    edit["old_string"].as_str().context("old_string required")?,
                    edit["new_string"].as_str().context("new_string required")?,
                    edit["replace_all"] == true,
                )?
                .0;
            }
            text
        } else {
            let original = String::from_utf8(before.context("Memory file not found")?)?;
            let old = input["old_string"]
                .as_str()
                .context("old_string required")?;
            let new = input["new_string"]
                .as_str()
                .context("new_string required")?;
            ensure!(!old.is_empty(), "old_string must be nonempty");
            let count = original.matches(old).count();
            ensure!(
                count > 0 && (count == 1 || input["replace_all"] == true),
                "old_string must match exactly and uniquely"
            );
            if input["replace_all"] == true {
                original.replace(old, new)
            } else {
                original.replacen(old, new, 1)
            }
        };
        let version = if is_profile {
            profile::write(root, filename, &text, expected)?
        } else {
            let store = store.as_ref().context("Missing writable memory store")?;
            if is_index {
                store.write_resident_index(text.as_bytes(), expected)?
            } else {
                store.put(filename, text.as_bytes(), expected)?.hash
            }
        };
        session.write(|w| {
            w.set_setting(
                settings::Setting::memory_receipt(receipt_key.clone()),
                &version,
            )
        })?;
        if is_index || is_profile {
            return Ok(json!({"success":true,"saved":filename,"version":version}));
        }
        let snapshot = store.context("Missing writable memory store")?.snapshot()?;
        let index = snapshot.index_context(&self.directory.join("MEMORY.md").to_string_lossy());
        Ok(
            json!({"success":true,"saved":filename,"version":version,"index_over_budget":index.truncated,"omitted":index.omitted}),
        )
    }
}

fn profile_patch(input: &Value) -> Result<(ParsedPatch, String)> {
    let patch = parse_patch(input["patch"].as_str().context("patch required")?)?;
    let path = match patch.operations.as_slice() {
        [PatchOperation::Add { path, .. } | PatchOperation::Update { path, .. }] => path.clone(),
        _ => anyhow::bail!("Profile memory patches support a single Add File or Update File only"),
    };
    Ok((patch, path))
}

/// Resolve for classification only. A dangling alias may designate a new protected file.
fn resolve_memory_target(path: &Path, links: usize) -> Result<PathBuf> {
    ensure!(links <= 40, "Too many symbolic links in file path");
    for ancestor in path.ancestors() {
        let tail = path.strip_prefix(ancestor)?;
        if let Ok(real) = ancestor.canonicalize() {
            return Ok(real.join(tail));
        }
        if let Ok(link) = std::fs::read_link(ancestor) {
            let mut destination = ancestor
                .parent()
                .context("Invalid symbolic link")?
                .join(link);
            // An empty component adds a trailing separator and makes a file link look like a directory.
            if !tail.as_os_str().is_empty() {
                destination.push(tail);
            }
            return resolve_memory_target(&destination, links + 1);
        }
    }
    Ok(path.to_owned())
}

/// Accept host-root aliases, but do not resolve any component below the host root.
fn profile_relative<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    let dir = path.ancestors().find(|dir| {
        let matches = |p: &Path, name: &str| {
            p.file_name().is_some_and(|n| {
                n == name
                    || (cfg!(any(windows, target_os = "macos")) && n.eq_ignore_ascii_case(name))
            })
        };
        matches(dir, "profile")
            && dir.parent().is_some_and(|p| matches(p, "memory"))
            && dir.ancestors().nth(2).is_some_and(|prefix| {
                dunce::simplified(prefix) == dunce::simplified(root)
                    || prefix.canonicalize().ok().as_deref() == Some(root)
            })
    })?;
    path.strip_prefix(dir).ok()
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn relevance(document: &crate::memory::files::MemoryDocument, query: &str) -> f64 {
    let terms = crate::memory::search_terms(&query.to_lowercase());
    if terms.is_empty() {
        return 0.0;
    }
    let ratio = |field: &str| {
        let lower = field.to_lowercase();
        terms
            .iter()
            .filter(|term| lower.contains(term.as_str()))
            .count() as f64
            / terms.len() as f64
    };
    0.25 * ratio(&document.name) + 0.5 * ratio(&document.description) + 0.25 * ratio(&document.body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    fn fixture() -> (tempfile::TempDir, FileMemory) {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
        let context =
            ServiceContext::open(paths, Arc::new(super::super::EnvironmentCredentials)).unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        crate::runtime::SessionStore::new(context.db.clone())
            .create_with_id(&workspace, "fixture", "fixture", &id)
            .unwrap();
        let memory = FileMemory::session(&context, &id).unwrap();
        (root, memory)
    }
    fn note(body: &str) -> String {
        format!("---\nname: 中文 preferences\ndescription: Rust testing 中文测试 preferences\nmetadata:\n  type: user\n---\n{body}\n")
    }
    #[test]
    fn file_memory_uses_current_preferences_and_leaves_the_archive_untouched() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::runtime::RuntimePaths::new(root.path().join("data")).unwrap();
        let context =
            ServiceContext::open(paths, Arc::new(super::super::EnvironmentCredentials)).unwrap();
        let archive = context.paths.data_dir.join("data/memory.sqlite3");
        std::fs::write(&archive, "archived data").unwrap();
        let default = config(&context).unwrap();
        assert_eq!(
            default.search_top_k,
            crate::memory::MemoryConfig::default().search_top_k
        );
        let updated = crate::memory::MemoryConfig {
            search_top_k: 3,
            ..default
        };
        save_config(&context, &updated).unwrap();
        assert_eq!(config(&context).unwrap().search_top_k, 3);
        assert_eq!(std::fs::read(&archive).unwrap(), b"archived data");
    }

    #[test]
    fn file_memory_cas_tools() {
        let (_root, memory) = fixture();
        let path = memory.directory.join("test.md");
        memory
            .tool(
                "Write",
                &json!({"content":note("Prefer isolated tests")}),
                "test.md",
                false,
            )
            .unwrap();
        assert_eq!(
            memory
                .target("Read", &json!({"file_path":path}), "/")
                .unwrap(),
            Some("test.md".into())
        );
        memory.tool("Read", &json!({}), "test.md", false).unwrap();
        let snapshot = memory.listing("").unwrap();
        let version = snapshot["items"][0]["version"].as_str().unwrap();
        memory
            .put(
                "test.md",
                &note("Another session wrote this"),
                Some(version),
            )
            .unwrap();
        assert!(memory
            .tool(
                "Edit",
                &json!({"old_string":"Another session", "new_string":"Current session"}),
                "test.md",
                false
            )
            .unwrap_err()
            .to_string()
            .contains("Conflict"));
        memory.tool("Read", &json!({}), "test.md", false).unwrap();
        memory
            .tool(
                "Edit",
                &json!({"old_string":"Another session", "new_string":"Current session"}),
                "test.md",
                false,
            )
            .unwrap();
        assert!(memory
            .store(false)
            .unwrap()
            .read("test.md")
            .unwrap()
            .unwrap()
            .document
            .body
            .contains("Current session"));
        memory
            .tool("ApplyPatch", &json!({}), "test.md", false)
            .unwrap();
        assert!(memory.listing("").unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    #[test]
    fn memory_oversized_disk_index_truncates_before_escaping_and_hashes_tail() {
        let (_root, memory) = fixture();
        memory.store(false).unwrap();
        let path = memory.directory.join("MEMORY.md");
        let shard = memory.session.as_ref().unwrap();
        std::fs::write(&path, "&".repeat(6000) + "TAIL-MARKER").unwrap();
        shard.admit_prompt("small", None, "typed").unwrap();
        let small = replay(shard).0.unwrap();
        assert_eq!(small.matches("&amp;").count(), 6000);
        assert!(small.contains("TAIL-MARKER"));
        let raw = "<".repeat(9 * 1024 * 1024);
        std::fs::write(&path, &raw).unwrap();
        shard.admit_prompt("large", None, "typed").unwrap();
        prompt::Admission::refresh(shard).unwrap();
        let block = &replay(shard).1[0].blocks[0];
        assert!(block.contains("[MEMORY.md truncated") && block.matches("&lt;").count() > 25000);
        std::fs::write(path, raw + "x").unwrap();
        shard.admit_prompt("tail changed", None, "typed").unwrap();
        prompt::Admission::refresh(shard).unwrap();
        assert_eq!(replay(shard).1.len(), 2);
    }

    fn replay(shard: &SessionDb) -> (Option<String>, Vec<crate::services::turn_context::Entry>) {
        let (history, boundary) = shard
            .read(|r| r.model_history(&crate::native_engine::provider_manager::ApiFormat::OpenAI))
            .unwrap();
        let (indexes, entries) = prompt::replay(shard, boundary.as_deref(), &history).unwrap();
        ((!indexes.is_empty()).then(|| indexes.join("\n")), entries)
    }

    #[test]
    fn memory_sync_boundary_freezes_the_current_scope() {
        let (_root, memory) = fixture();
        memory.store(false).unwrap();
        let path = memory.directory.join("MEMORY.md");
        let shard = memory.session.as_ref().unwrap();
        std::fs::write(&path, "SESSION_INDEX").unwrap();
        shard.admit_prompt("initial", None, "typed").unwrap();
        let mut row = shard.read(|r| r.messages()).unwrap().remove(0);
        for promote in [false, true] {
            row.id = uuid::Uuid::new_v4().to_string();
            row.sort_order += 1;
            row.content = format!("sync {promote}");
            let sync = |row| {
                memory
                    .context
                    .db
                    .sync_conversation(shard.id(), None, &[row])
                    .unwrap()
            };
            if promote {
                row.is_compact_boundary = false;
                sync(row.clone());
            }
            let index = format!("SYNC_INDEX_{promote}");
            std::fs::write(&path, &index).unwrap();
            row.is_compact_boundary = true;
            sync(row.clone());
            assert!(replay(shard).0.unwrap_or_default().contains(&index));
            std::fs::write(&path, "UNADMITTED_EDIT").unwrap();
            row.content.push('!');
            sync(row.clone());
            assert!(replay(shard).0.unwrap_or_default().contains(&index));
        }
    }

    fn compact(shard: &SessionDb) {
        let prepared = crate::services::compaction::prepare(shard, shard.id()).unwrap();
        crate::services::compaction::commit(shard, prepared, "same summary").unwrap();
    }

    #[test]
    fn memory_first_chat_uses_the_producer_origin_for_initial_and_later_submissions() {
        let (_root, memory) = fixture();
        let stores = &memory.context.db;
        let id = "generated-first-chat";
        let content = json!("generated directive");
        let (lease, sealed) = stores
            .admit_chat_execution(id, "model", Some(&content), "delegation")
            .unwrap();
        assert!(sealed);
        drop(lease);
        stores
            .admit_chat_message(id, "model", Some(&content), "mcp_prompt")
            .unwrap();
        let shard = stores.open_session(id).unwrap();
        shard
            .read(|r| {
                assert!(r.authority()?.is_empty());
                let messages = r.messages()?;
                assert_eq!(messages.len(), 2);
                assert_eq!(
                    r.message_metadata(&messages[0].id)?.unwrap()["promptOrigin"],
                    "delegation"
                );
                assert_eq!(
                    r.message_metadata(&messages[1].id)?.unwrap()["promptOrigin"],
                    "mcp_prompt"
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn memory_claimed_boundary_freezes_its_own_index_and_origin() {
        let (_root, memory) = fixture();
        let shard = memory.session.as_ref().unwrap();
        memory.store(false).unwrap();
        let index = memory.directory.join("MEMORY.md");
        std::fs::write(&index, "CLAIMED-INDEX").unwrap();
        shard
            .write(|w| {
                w.append("user", "question")?;
                w.append("assistant", "answer")?;
                w.request_compaction("retain", 50, 100)
            })
            .unwrap();
        let owner = shard.delivery_owner().unwrap();
        let claim = owner.claim_compaction().unwrap().unwrap();
        let id = owner.finish_compaction(&claim, &"finished".into()).unwrap();
        drop(owner);
        std::fs::write(index, "later").unwrap();
        assert_eq!(
            shard.read(|r| r.message_metadata(&id)).unwrap().unwrap()["promptOrigin"],
            "compaction"
        );
        assert!(replay(shard).0.unwrap().contains("CLAIMED-INDEX"));
    }

    #[test]
    fn memory_partial_boundary_supersedes_copied_indexes() {
        use crate::services::compaction::{commit_part, Part};
        let (_root, memory) = fixture();
        let shard = memory.session.as_ref().unwrap();
        memory.put("note.md", &note("retained fact"), None).unwrap();
        let index = memory.directory.join("MEMORY.md");
        std::fs::write(&index, "INDEX-A").unwrap();
        shard.admit_prompt("first", None, "typed").unwrap();
        std::fs::write(&index, "INDEX-B").unwrap();
        let kept = shard.admit_prompt("preferences", None, "typed").unwrap();
        prompt::Admission::refresh(shard).unwrap();
        let prepared = shard.prepare_summary_part(&kept, Part::UpTo).unwrap();
        std::fs::write(&index, "INDEX-C").unwrap();
        let (branch, _) = commit_part(
            &memory.context.db,
            shard.id(),
            &kept,
            Part::UpTo,
            prepared,
            "summary",
        )
        .unwrap();
        let branch = memory.context.db.open_session(&branch).unwrap();
        let (prefix, entries) = replay(&branch);
        assert!(prefix.unwrap().contains("INDEX-C"));
        assert!(entries.is_empty());
        branch.admit_prompt("preferences", None, "typed").unwrap();
        assert!(replay(&branch).1.is_empty());
        assert!(replay(shard)
            .1
            .last()
            .unwrap()
            .blocks
            .join("")
            .contains("INDEX-B"));
    }

    #[test]
    fn memory_text_boundary_rebuilds_the_current_scope_prefix() {
        let (root, first) = fixture();
        let workspace = root.path().join("workspace");
        first.store(false).unwrap();
        std::fs::write(first.directory.join("MEMORY.md"), "SCOPE-A").unwrap();
        let id = crate::runtime::SessionStore::new(first.context.db.clone())
            .create(&workspace, "fixture", "fixture")
            .unwrap();
        let shard = first.context.db.open_session(&id).unwrap();
        shard.admit_prompt("hello", None, "typed").unwrap();
        let second_root = root.path().join("other");
        std::fs::create_dir(&second_root).unwrap();
        crate::services::session_workspace::change(
            &first.context.db,
            &id,
            &workspace,
            second_root.to_str().unwrap(),
            true,
        )
        .unwrap();
        let second = FileMemory::session(&first.context, &id).unwrap();
        assert_ne!(first.scope.key(), second.scope.key());
        second.store(false).unwrap();
        std::fs::write(second.directory.join("MEMORY.md"), "SCOPE-B").unwrap();
        shard.admit_prompt("next", None, "typed").unwrap();
        prompt::Admission::refresh(&shard).unwrap();
        let (prefix, entries) = replay(&shard);
        assert!(prefix.iter().all(|block| !block.contains("SCOPE-A")));
        assert!(entries[0].blocks[0].contains("SCOPE-B"));
        compact(&shard);
        std::fs::write(second.directory.join("MEMORY.md"), "later edit").unwrap();
        let (prefix, turns) = replay(&shard);
        let prefix = prefix.unwrap();
        assert!(prefix.contains("SCOPE-B") && !prefix.contains("SCOPE-A"));
        assert!(turns.is_empty());
    }

    #[test]
    fn file_memory_plan_never_creates_repairs_or_writes() {
        let (_root, memory) = fixture();
        prompt::Admission::session(memory.session.as_ref().unwrap())
            .unwrap()
            .frozen_index()
            .unwrap();
        assert!(!memory.directory.exists());
        memory.put("test.md", &note("Fact"), None).unwrap();
        std::fs::write(memory.directory.join("MEMORY.md"), "broken index\n").unwrap();
        let before = std::fs::read(memory.directory.join("MEMORY.md")).unwrap();
        let index = prompt::Admission::session(memory.session.as_ref().unwrap())
            .unwrap()
            .frozen_index()
            .unwrap()
            .render()
            .join("\n");
        assert!(index.contains("broken index"));
        assert_eq!(
            std::fs::read(memory.directory.join("MEMORY.md")).unwrap(),
            before
        );
        assert!(memory
            .tool(
                "Write",
                &json!({"content":note("Changed")}),
                "test.md",
                true
            )
            .is_err());
        memory.tool("Read", &json!({}), "test.md", true).unwrap();
    }
    #[test]
    fn profile_memory_tools_preserve_limits_receipts_and_direct_markdown() -> Result<()> {
        let (_tmp, memory) = fixture();
        let root = &memory.context.paths.data_dir;
        let path = root.join("memory/profile/MEMORY.md");
        assert_eq!(profile_path(root), path);
        let dir = path.parent().unwrap();
        let session = memory.session.as_ref().unwrap();
        let call = |tool, name: &str, mut input: Value, plan| -> Result<Value> {
            input["file_path"] = json!(dir.join(name));
            let target = memory.target(tool, &input, "")?.expect("managed profile");
            memory.tool(tool, &input, &target, plan)
        };
        let mut cfg = config(&memory.context)?;
        cfg.profile_enabled = false;
        save_config(&memory.context, &cfg)?;
        initialize_startup_indexes(&memory.context, session)?;
        assert_eq!(read_profile(root)?, "");
        assert!(!dir.exists());
        assert!(call("Write", "MEMORY.md", json!({"content":"off"}), false).is_err());
        cfg.profile_enabled = true;
        save_config(&memory.context, &cfg)?;
        initialize_startup_indexes(&memory.context, session)?;
        assert_eq!(std::fs::read(&path)?, b"");
        let write = |text: &str| call("Write", "MEMORY.md", json!({"content":text}), false);
        assert!(write("unread").is_err());
        call("Read", "MEMORY.md", json!({}), true)?;
        let reference = "\n[Detail](detail.md)";
        let full = format!(
            "{}{reference}",
            "🙂".repeat(2000 - reference.chars().count())
        );
        write(&full)?;
        assert!(write(&format!("!{full}")).is_err());
        assert_eq!(read_profile(root)?, full);
        call(
            "Write",
            "detail.md",
            json!({"content":"detail only"}),
            false,
        )?;
        assert_eq!(
            call("Read", "detail.md", json!({}), true)?["content"],
            "1\tdetail only"
        );
        assert_eq!(read_profile(root)?, full);
        let lines = "x\n".repeat(200);
        write(&lines)?;
        assert!(write(&format!("{lines}x")).is_err());
        assert_eq!(read_profile(root)?, lines);
        write("one\r\ntwo")?;
        let edits = json!({"edits":[{"old_string":"one\ntwo","new_string":"three\nfour"},{"old_string":"four","new_string":"five"}]});
        assert!(call("MultiEdit", "MEMORY.md", edits.clone(), true).is_err());
        call("Edit", "MEMORY.md", edits, false)?;
        for second in [
            json!({"old_string":"absent","new_string":"x"}),
            json!({"old_string":"five","new_string":"z".repeat(2000)}),
        ] {
            assert!(call(
                "Edit",
                "MEMORY.md",
                json!({"edits":[{"old_string":"three","new_string":"ok"},second]}),
                false
            )
            .is_err());
        }
        assert_eq!(read_profile(root)?, "three\r\nfive");
        initialize_startup_indexes(&memory.context, session)?;
        assert_eq!(read_profile(root)?, "three\r\nfive");
        std::fs::write(&path, "outside\nchange")?;
        let edit = json!({"old_string":"change","new_string":"edit"});
        call("Read", "MEMORY.md", json!({"limit":1}), false)?;
        assert!(call("Edit", "MEMORY.md", edit.clone(), false).is_err());
        call("Read", "MEMORY.md", json!({}), false)?;
        call("Edit", "MEMORY.md", edit, false)?;
        assert_eq!(read_profile(root)?, "outside\nedit");
        assert!(memory.target("ApplyPatch", &json!({"patch":format!("*** Begin Patch\n*** Delete File: {}\n*** End Patch", dir.join("detail.md").display())}), "").is_err());
        assert!(call(
            "Write",
            "../profile/other.md",
            json!({"content":"x"}),
            false
        )
        .is_err());
        let target = memory
            .target("Read", &json!({"file_path":path}), "")?
            .unwrap();
        cfg.profile_enabled = false;
        save_config(&memory.context, &cfg)?;
        assert!(call("Read", "detail.md", json!({}), false).is_err());
        assert!(memory.tool("Read", &json!({}), &target, false).is_err());
        assert_eq!(read_profile(root)?, "outside\nedit");
        Ok(())
    }

    #[test]
    fn profile_patch_checks_read_version_and_limits_before_writing() -> Result<()> {
        let (_tmp, memory) = fixture();
        let root = &memory.context.paths.data_dir;
        initialize_startup_indexes(&memory.context, memory.session.as_ref().unwrap())?;
        let path = profile_path(root);
        let read = json!({"file_path": path});
        let target = memory.target("Read", &read, "")?.unwrap();
        let patch = |hunk: &str, plan| {
            let input = json!({"patch":format!("*** Begin Patch\n*** Update File: {}\n@@\n{hunk}\n*** End Patch", path.display())});
            let target = memory.target("ApplyPatch", &input, "")?.unwrap();
            memory.tool("ApplyPatch", &input, &target, plan)
        };
        let unread = patch("+first", false).unwrap_err();
        assert!(unread.to_string().contains("Read the complete memory file"));
        memory.tool("Read", &read, &target, false)?;
        assert!(patch("+first", true).is_err());
        assert_eq!(std::fs::read(&path)?, b"");
        std::fs::write(&path, "keep\r\nold\r\n")?;
        let stale = patch("-old\n+new", false).unwrap_err();
        assert!(stale.to_string().contains("Conflict"));
        assert_eq!(std::fs::read(&path)?, b"keep\r\nold\r\n");
        memory.tool("Read", &read, &target, false)?;
        assert!(patch("-old\n+new\n@@\n-absent\n+bad", false).is_err());
        assert!(patch(&format!("-old\n+{}", "字".repeat(2000)), false).is_err());
        assert_eq!(std::fs::read(&path)?, b"keep\r\nold\r\n");
        assert_eq!(patch("-old\n+new", false)?["saved"], "MEMORY.md");
        assert_eq!(std::fs::read(path)?, b"keep\r\nnew\r\n");
        Ok(())
    }

    #[test]
    fn profile_patch_add_is_create_only_and_rejects_other_operations() -> Result<()> {
        let (tmp, memory) = fixture();
        let path = profile_path(&memory.context.paths.data_dir).with_file_name("detail.md");
        let patch = |body: &str| {
            let input = json!({"patch": format!("*** Begin Patch\n{body}\n*** End Patch")});
            let target = memory.target("ApplyPatch", &input, "")?.unwrap();
            memory.tool("ApplyPatch", &input, &target, false)
        };
        let p = path.display();
        let outside = tmp.path().join("outside.md");
        assert!(patch(&format!("*** Update File: {p}\n@@\n+missing")).is_err());
        patch(&format!("*** Add File: {p}\n+detail"))?;
        for body in [
            format!("*** Add File: {p}\n+overwrite"),
            format!("*** Delete File: {p}"),
            format!("*** Update File: {p}\n*** Move to: {}", outside.display()),
            format!(
                "*** Update File: {p}\n@@\n-detail\n+new\n*** Add File: {}\n+bad",
                outside.display()
            ),
        ] {
            assert!(patch(&body).is_err(), "{body}");
        }
        assert_eq!(std::fs::read(path)?, b"detail\n");
        assert!(!outside.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn profile_memory_rejects_links_and_oversized_external_files() -> Result<()> {
        use std::os::unix::fs::symlink;
        let (tmp, memory) = fixture();
        let root = &memory.context.paths.data_dir;
        let path = profile_path(root);
        let dir = path.parent().unwrap();
        std::fs::create_dir_all(dir)?;
        let outside = tmp.path().join("outside.md");
        std::fs::write(&outside, "private")?;
        symlink(&outside, &path)?;
        assert!(read_profile(root).is_err());
        let target = memory
            .target("Write", &json!({"file_path":path}), "")?
            .unwrap();
        assert!(memory
            .tool("Write", &json!({"content":"no"}), &target, false)
            .is_err());
        assert_eq!(std::fs::read_to_string(&outside)?, "private");
        std::fs::remove_file(&path)?;
        for external in ["a".repeat(2001), "x\n".repeat(201), "🙂".repeat(2001)] {
            std::fs::write(&path, external)?;
            assert!(read_profile(root).is_err());
        }
        let dangling = tmp.path().join("missing.md");
        symlink(dir.join("not-created.md"), &dangling)?;
        assert!(memory
            .target("Write", &json!({"file_path":dangling}), "")
            .is_err());
        let alias = tmp.path().join("alias");
        symlink(dir, &alias)?;
        assert!(memory
            .target("Write", &json!({"file_path":alias.join("new.md")}), "")
            .is_err());
        symlink(&outside, dir.join("outbound.md"))?;
        assert!(memory
            .target("Write", &json!({"file_path":alias.join("outbound.md")}), "")
            .is_err());
        let moved = tmp.path().join("moved");
        std::fs::rename(dir, &moved)?;
        symlink(&moved, dir)?;
        #[cfg(target_os = "macos")]
        assert!(memory
            .target(
                "Write",
                &json!({"file_path":root.join("MEMORY/PROFILE/new.md")}),
                ""
            )
            .is_err());
        assert!(read_profile(root).is_err());
        assert!(memory
            .tool("Write", &json!({"content":"no"}), &target, false)
            .is_err());
        Ok(())
    }

    #[test]
    fn global_memory_first_use_with_plain_path() {
        let (root, memory) = fixture();
        let dir = dunce::simplified(root.path()).join("data/data/memory/global");
        let call = |tool, file: &str, mut input: Value| -> Result<Value> {
            input["file_path"] = json!(dir.join(file));
            let target = memory.target(tool, &input, "")?.expect("managed path");
            memory.tool(tool, &input, &target, false)
        };
        let mut cfg = config(&memory.context).unwrap();
        cfg.global_enabled = false;
        save_config(&memory.context, &cfg).unwrap();
        initialize_global_index(&memory.context).unwrap();
        assert!(!dir.exists());
        cfg.global_enabled = true;
        save_config(&memory.context, &cfg).unwrap();
        initialize_global_index(&memory.context).unwrap();
        assert_eq!(call("Read", "MEMORY.md", json!({})).unwrap()["content"], "");
        call("Write", "test.md", json!({"content":note("Original fact")})).unwrap();
        call("Read", "MEMORY.md", json!({})).unwrap();
        call(
            "Write",
            "MEMORY.md",
            json!({"content":"- [Test](test.md): A saved fact.\n"}),
        )
        .unwrap();
        assert!(call("Read", "MEMORY.md", json!({})).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("test.md"));
        let index = std::fs::read(dir.join("MEMORY.md")).unwrap();
        initialize_global_index(&memory.context).unwrap();
        assert_eq!(std::fs::read(dir.join("MEMORY.md")).unwrap(), index);
        cfg.global_enabled = false;
        cfg.project_enabled = false;
        cfg.session_enabled = false;
        save_config(&memory.context, &cfg).unwrap();
        call("Read", "test.md", json!({})).unwrap();
        call(
            "Edit",
            "test.md",
            json!({"old_string":"Original fact","new_string":"Updated fact"}),
        )
        .unwrap();
        assert!(std::fs::read_to_string(dir.join("test.md"))
            .unwrap()
            .contains("Updated fact"));
    }

    #[test]
    fn archive_overflow_is_scoped_and_checks_live_count_and_version() -> Result<()> {
        use std::fs;
        let (_root, memory) = fixture();
        let session = memory.session.as_ref().unwrap();
        let data = &memory.context.paths.data_dir;
        let mut cfg = config(&memory.context)?;
        cfg.team_enabled = true;
        save_config(&memory.context, &cfg)?;
        let binding = super::super::teams::team_path(data, "alpha");
        fs::create_dir_all(binding.parent().unwrap())?;
        fs::write(
            &binding,
            serde_json::to_vec(
                &json!({"name":"alpha","createdAt":1,"leadAgentId":"team-lead@alpha","leadSessionId":session.id(),"members":[]}),
            )?,
        )?;
        let dirs = memory.maintenance_directories()?;
        assert_eq!(
            dirs.iter().map(|d| d.0).collect::<Vec<_>>(),
            ["global", "team", "project", "session"]
        );
        let bytes =
            |i| note("Exact original.\r\n中文").replace("中文 preferences", &format!("Item {i}"));
        for (_, dir) in &dirs {
            fs::create_dir_all(dir)?;
            for i in 0..100 {
                fs::write(dir.join(format!("{i}.md")), bytes(i))?;
            }
            fs::write(dir.join("invalid.md"), "not an entry")?;
        }
        assert!(memory.overflow_scopes()?.is_empty());
        for (_, dir) in &dirs {
            fs::write(dir.join("100.md"), bytes(100))?;
        }
        let scopes = memory.overflow_scopes()?;
        assert_eq!(scopes.len(), 4);
        for scope in &scopes {
            assert_eq!(scope.candidates.len(), 101);
            let e = &scope.candidates[0];
            assert_eq!((&*e.filename, &*e.name), ("0.md", "Item 0"));
            assert_eq!(
                e.version,
                crate::memory::files::content_hash(bytes(0).as_bytes())
            );
        }
        let scope = &scopes[2];
        let file = scope.directory.join("0.md");
        for denied in [file.clone(), scope.directory.join("MEMORY.md")] {
            assert!(memory
                .archive_selected(scope, &[0, 1], &|p| p != denied)
                .is_err());
        }
        let target = &scope.candidates[1].filename;
        assert!(memory
            .archive_selected(scope, &[0, 1], &|p| {
                !(p.starts_with(scope.directory.join("archive")) && p.ends_with(target))
            })
            .is_err());
        assert_eq!(fs::read(&file)?, bytes(0).as_bytes());
        assert!(!scope.directory.join("archive").exists());
        let apply =
            |scope: &Scope, selected: &[usize]| memory.archive_selected(scope, selected, &|_| true);
        let newer = bytes(0) + "later";
        fs::write(&file, &newer)?;
        assert_eq!(apply(scope, &[0])?, 0);
        assert_eq!(fs::read(&file)?, newer.as_bytes());
        fs::write(&file, bytes(0))?;
        assert_eq!(apply(scope, &[0, 1])?, 1);
        assert_eq!(apply(scope, &[1])?, 0);
        fs::write(&file, &newer)?;
        let newer_scope = memory
            .overflow_scopes()?
            .into_iter()
            .find(|s| s.kind == "project")
            .unwrap();
        assert_eq!(apply(&newer_scope, &[0])?, 1);
        let mut copies = fs::read_dir(scope.directory.join("archive"))?
            .map(|d| fs::read_to_string(d?.path().join("0.md")))
            .collect::<std::io::Result<Vec<_>>>()?;
        copies.sort();
        assert_eq!(copies, [bytes(0), newer]);
        #[cfg(unix)]
        {
            let global = &scopes[0].directory;
            let saved = global.with_file_name("global-saved");
            fs::rename(global, &saved)?;
            std::os::unix::fs::symlink(&saved, global)?;
            let remaining = memory.overflow_scopes()?;
            assert_eq!(
                remaining
                    .iter()
                    .map(|s| s.kind.as_str())
                    .collect::<Vec<_>>(),
                ["team", "session"]
            );
            fs::remove_file(global)?;
            fs::rename(saved, global)?;
        }
        assert_eq!(apply(&scopes[0], &[0])?, 1);
        assert_eq!(apply(&scopes[1], &[0])?, 1);
        cfg.global_enabled = false;
        save_config(&memory.context, &cfg)?;
        fs::remove_file(binding)?;
        assert!(apply(&scopes[0], &[0]).is_err());
        assert!(apply(&scopes[1], &[0]).is_err());
        assert_eq!(apply(&scopes[3], &[0])?, 1);
        Ok(())
    }

    #[test]
    fn team_memory_requires_matching_agent_team_membership() -> Result<()> {
        let (_root, memory) = fixture();
        let data = &memory.context.paths.data_dir;
        let session = memory.session.as_ref().unwrap().id();
        let target = |team: &str| {
            let path = data.join("data/memory/teams").join(team).join("fact.md");
            memory.target("Write", &json!({"file_path": path}), "")
        };
        assert!(target("alpha").is_err());
        for (team, lead) in [("alpha", session), ("beta", "other-session")] {
            let path = super::super::teams::team_path(data, team);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(
                path,
                serde_json::to_vec(&json!({
                    "name": team, "createdAt": 1, "leadAgentId": format!("team-lead@{team}"),
                    "leadSessionId": lead, "members": []
                }))?,
            )?;
        }
        assert!(target("alpha")?.is_some());
        assert!(target("beta").is_err());
        Ok(())
    }

    #[test]
    fn file_memory_target_rejects_other_scopes_traversal_and_mixed_patches() {
        let (_root, memory) = fixture();
        let directory = memory.directory.to_string_lossy();
        let sep = std::path::MAIN_SEPARATOR;
        for path in [
            PathBuf::from(format!("{directory}{sep}..{sep}memory{sep}test.md")),
            PathBuf::from(format!(
                "{directory}{sep}..{sep}..{sep}other{sep}memory{sep}test.md"
            )),
            memory
                .context
                .paths
                .data_dir
                .join("data/memory/state/catalog.json"),
        ] {
            assert!(
                memory
                    .target("Write", &json!({"file_path":path}), "/")
                    .is_err(),
                "{path:?}"
            );
        }
        let path = memory.directory.join("test.md");
        assert!(memory.target("ApplyPatch",&json!({"patch":format!("*** Begin Patch\n*** Delete File: {}\n*** Delete File: outside.txt\n*** End Patch",path.display())}),"/").is_err());
        assert!(memory.target("ApplyPatch",&json!({"patch":format!("*** Begin Patch\n*** Delete File: {}\n*** End Patch",path.display())}),"/").unwrap().is_some());
        assert!(memory
            .target("Write", &json!({"file_path":"ordinary.md"}), "/tmp")
            .unwrap()
            .is_none());
    }
    #[test]
    fn file_memory_scope_selection_and_restart_binding() {
        let (_root, memory) = fixture();
        assert!(FileMemory::select(&memory.context, &Selection::default()).is_err());
        let again =
            FileMemory::session(&memory.context, memory.session.as_ref().unwrap().id()).unwrap();
        assert_eq!(again.scope.key(), memory.scope.key());
        memory
            .session
            .as_ref()
            .unwrap()
            .write(|w| {
                let (project, _) = w.setting(settings::MEMORY_SCOPE)?.unwrap();
                w.set_setting(settings::MEMORY_SCOPE, &(project, "other".into()))
            })
            .unwrap();
        assert!(
            FileMemory::session(&memory.context, memory.session.as_ref().unwrap().id()).is_err()
        );
        assert!(memory
            .context
            .global_setting::<bool>(GlobalSetting::MachinePreference("memory.files.active"))
            .unwrap()
            .unwrap());
    }
    #[test]
    fn file_memory_in_place_clone_keeps_only_the_existing_session_binding() -> Result<()> {
        let (root, memory) = fixture();
        let workspace = root.path().join("workspace");
        let session = memory.session.as_ref().unwrap();
        let entry = memory.put("fact.md", &note("Before Git"), None)?;
        session.admit_prompt("Clone here", None, "typed")?;
        let origin = root.path().join("origin.git");
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet", "--bare"])
            .arg(&origin)
            .status()?
            .success());
        assert!(std::process::Command::new("git")
            .args(["clone", "--quiet"])
            .arg(&origin)
            .arg(&workspace)
            .status()?
            .success());

        prompt::Admission::refresh(session)?;
        memory.put("fact.md", &note("Same turn"), entry["version"].as_str())?;
        let resumed = FileMemory::session(&memory.context, session.id())?;
        assert_eq!(resumed.directory, memory.directory);
        assert!(resumed.listing("")?["items"][0]["content"]
            .as_str()
            .unwrap()
            .ends_with("\nSame turn\n"));

        let sessions = crate::runtime::SessionStore::new(memory.context.db.clone());
        let new_id = sessions.create(&workspace, "fixture", "fixture")?;
        let fresh = FileMemory::session(&memory.context, &new_id)?;
        assert_eq!(
            fresh.scope,
            FileMemory::workspace(&memory.context, &workspace)?.scope
        );
        assert_ne!(fresh.scope, resumed.scope);
        assert!(fresh.listing("")?["items"].as_array().unwrap().is_empty());

        std::fs::rename(workspace.join(".git"), root.path().join("saved.git"))?;
        let error = fresh.listing("").unwrap_err();
        assert!(format!("{error:#}").contains("explicitly rebind"));
        Ok(())
    }

    #[test]
    fn file_memory_does_not_accept_a_git_directory_outside_the_bound_root() -> Result<()> {
        let (root, memory) = fixture();
        let workspace = root.path().join("workspace");
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet", "--separate-git-dir"])
            .arg(root.path().join("external.git"))
            .arg(workspace)
            .status()?
            .success());
        let session = memory.session.as_ref().unwrap();
        let error = FileMemory::session(&memory.context, session.id())
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("explicitly rebind"));
        let (_, key) = session.read(|r| r.setting(settings::MEMORY_SCOPE))?.unwrap();
        assert_eq!(key, memory.scope.key());
        Ok(())
    }

    #[test]
    fn paused_memory_protects_both_projects_and_recovers_when_git_returns() -> Result<()> {
        let (root, plain) = fixture();
        let ws = root.path().join("workspace");
        assert!(std::process::Command::new("git").arg("init").arg("-q").arg(&ws).status()?.success());
        let id = crate::runtime::SessionStore::new(plain.context.db.clone()).create(&ws, "fixture", "fixture")?;
        let git = FileMemory::session(&plain.context, &id)?;
        let shard = git.session.as_ref().unwrap();
        git.put("saved.md", &note("Original"), None)?;
        let before = std::fs::read(git.directory.join("MEMORY.md"))?;
        std::fs::rename(ws.join(".git"), root.path().join("previous.git"))?;
        let paused = FileMemory::from_session(&plain.context, shard.clone(), None)?;
        assert!(paused.suspension.as_deref().unwrap().contains(".git"));
        initialize_startup_indexes(&plain.context, shard)?;
        assert!(!plain.directory.join("MEMORY.md").exists());
        for dir in [&git.directory, &plain.directory] {
            for tool in ["Read", "Write"] {
                let path = dir.join("saved.md");
                assert!(paused.target(tool, &json!({"file_path":path}), "/").is_err());
                assert!(paused.tool(tool, &json!({}), path.to_str().unwrap(), false).is_err());
            }
        }
        assert!(git.tool("Read", &json!({}), "saved.md", true).is_err());
        let local = shard.memory_directory().join("MEMORY.md");
        assert!(paused.tool("Read", &json!({}), local.to_str().unwrap(), true).is_ok());
        assert!(paused.listing("").is_err() && paused.put("extra.md", &note("No"), None).is_err());
        assert_eq!(std::fs::read(git.directory.join("MEMORY.md"))?, before);
        assert_eq!(shard.read(|r| r.setting(settings::MEMORY_SCOPE))?.unwrap().1, git.scope.key());
        std::fs::rename(root.path().join("previous.git"), ws.join(".git"))?;
        assert!(suspension_warning(&git.context, &id)?.is_none());
        assert_eq!(FileMemory::session(&git.context, &id)?.listing("")?["items"][0]["id"], "saved.md");
        Ok(())
    }

    #[test]
    fn file_memory_sessions_share_git_worktrees_and_rebind_explicit_multi_root() {
        let (root, fixture) = fixture();
        let repo = root.path().join("repo");
        let tree = root.path().join("linked");
        std::fs::create_dir_all(repo.join(".git/objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git/refs/heads")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(&tree).unwrap();
        let metadata = repo.join(".git/worktrees/linked");
        std::fs::create_dir_all(&metadata).unwrap();
        std::fs::write(metadata.join("HEAD"), "ref: refs/heads/linked\n").unwrap();
        std::fs::write(metadata.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            metadata.join("gitdir"),
            format!("{}\n", tree.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", metadata.display()),
        )
        .unwrap();
        let sessions = crate::runtime::SessionStore::new(fixture.context.db.clone());
        let first_id = sessions.create(&repo, "fixture", "fixture").unwrap();
        let first = FileMemory::session(&fixture.context, &first_id).unwrap();
        first
            .put("test.md", &note("Shared across worktrees"), None)
            .unwrap();
        for path in [repo.join("src"), tree] {
            let id = sessions.create(&path, "fixture", "fixture").unwrap();
            let second = FileMemory::session(&fixture.context, &id).unwrap();
            assert_eq!(first.scope, second.scope);
            assert_eq!(
                second.listing("").unwrap()["items"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        let other = root.path().join("extra");
        std::fs::create_dir(&other).unwrap();
        crate::services::session_workspace::change(
            &fixture.context.db,
            &first_id,
            &repo,
            other.to_str().unwrap(),
            true,
        )
        .unwrap();
        let rebound = FileMemory::session(&fixture.context, &first_id).unwrap();
        assert_ne!(first.scope, rebound.scope);
        assert!(first.store(false).is_err());
        assert!(rebound.listing("").unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn file_memory_home_is_private_and_owned_children_share_it() {
        let (_root, fixture) = fixture();
        let home = dirs::home_dir().unwrap();
        // Only the temporary database is written; Home is an existing root.
        let sessions = crate::runtime::SessionStore::new(fixture.context.db.clone());
        let parent_id = sessions.create(&home, "fixture", "fixture").unwrap();
        let other_id = sessions.create(&home, "fixture", "fixture").unwrap();
        let parent = FileMemory::session(&fixture.context, &parent_id).unwrap();
        let other = FileMemory::session(&fixture.context, &other_id).unwrap();
        assert!(parent.scope.is_private());
        assert_ne!(parent.scope, other.scope);
        let child_id = sessions.create(&home, "fixture", "fixture").unwrap();
        let child = parent.child(&child_id).unwrap();
        assert_eq!(parent.scope, child.scope);
        assert_eq!(
            FileMemory::session(&fixture.context, &child_id)
                .unwrap()
                .scope,
            parent.scope
        );
        assert!(FileMemory::workspace(&fixture.context, &home).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn file_memory_tools_reject_links() {
        let (root, memory) = fixture();
        memory.store(false).unwrap();
        let external = root.path().join("outside.md");
        std::fs::write(&external, note("outside")).unwrap();
        std::os::unix::fs::symlink(&external, memory.directory.join("test.md")).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&memory.directory, &alias).unwrap();
        assert!(memory
            .target("Write", &json!({"file_path":alias.join("new.md")}), "/")
            .is_err());
        let nested = memory.directory.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let nested_alias = root.path().join("nested-alias");
        std::os::unix::fs::symlink(nested, &nested_alias).unwrap();
        for path in [alias.join("test.md"), nested_alias.join("../test.md")] {
            let error = memory
                .target("Read", &json!({"file_path": path}), "/")
                .unwrap_err();
            assert!(
                error.to_string().contains("symbolic links")
                    || error.to_string().contains("traversal"),
                "{error:#}"
            );
        }
        assert!(memory.tool("Read", &json!({}), "test.md", false).is_err());
        assert!(memory
            .tool(
                "Write",
                &json!({"content":note("changed")}),
                "test.md",
                false
            )
            .is_err());
        assert!(std::fs::read_to_string(external)
            .unwrap()
            .contains("outside"));
    }
    #[test]
    fn memory_sync_tied_boundary_supersedes_index() {
        let (_root, memory) = fixture();
        memory.store(false).unwrap();
        let path = memory.directory.join("MEMORY.md");
        let shard = memory.session.as_ref().unwrap();
        std::fs::write(&path, "EARLIER_A").unwrap();
        shard.admit_prompt("old", None, "typed").unwrap();
        std::fs::write(&path, "OUTDATED_B").unwrap();
        shard.admit_prompt("retained", None, "typed").unwrap();
        prompt::Admission::refresh(shard).unwrap();
        let mut rows = shard.repository().messages().unwrap();
        let mut boundary = rows.remove(0);
        boundary.is_compact_boundary = true;
        boundary.sort_order = rows[0].sort_order;
        std::fs::write(&path, "FROZEN_C").unwrap();
        memory
            .context
            .db
            .sync_conversation(shard.id(), None, &[boundary])
            .unwrap();
        let (prefix, entries) = replay(shard);
        assert!(
            prefix.unwrap().contains("FROZEN_C")
                && !json!(entries).to_string().contains("OUTDATED_B")
        );
    }

    #[test]
    fn memory_sync_demotion_restores_index() {
        let (_root, mem) = fixture();
        mem.store(false).unwrap();
        let shard = mem.session.as_ref().unwrap();
        let path = mem.directory.join("MEMORY.md");
        std::fs::write(&path, "ORIGINAL_FROZEN_A").unwrap();
        shard.admit_prompt("prior", None, "typed").unwrap();
        let mut row = shard.read(|r| r.messages()).unwrap()[0].clone();
        row.id = uuid::Uuid::new_v4().to_string();
        row.sort_order += 1;
        row.content = "sync marker".into();
        let sync = |m| {
            mem.context
                .db
                .sync_conversation(shard.id(), None, &[m])
                .unwrap()
        };
        sync(row.clone());
        std::fs::write(&path, "RETAINED_B").unwrap();
        shard.admit_prompt("receives B", None, "typed").unwrap();
        prompt::Admission::refresh(shard).unwrap();
        let (original, entries) = replay(shard);
        assert!(json!(entries).to_string().contains("RETAINED_B"));
        std::fs::write(&path, "TEMPORARY_C").unwrap();
        row.is_compact_boundary = true;
        sync(row.clone());
        assert!(replay(shard).0.unwrap().contains("TEMPORARY_C"));
        row.is_compact_boundary = false;
        // The changed sync payload is a fresh digest, so it exercises demotion.
        row.content.push_str(" demoted");
        sync(row.clone());
        let (after, saved) = replay(shard);
        assert_eq!(after, original);
        assert!(json!(saved).to_string().contains("RETAINED_B"));
    }
    #[test]
    fn memory_sync_interruption_preserves_scope() -> Result<()> {
        use crate::db::session_store::{Phase, Stores, SyncHeader};
        let (root, mem_a) = fixture();
        let shard = mem_a.session.as_ref().unwrap();
        let stores = &mem_a.context.db;
        let ws_b = root.path().join("other-project");
        std::fs::create_dir(&ws_b)?;
        let b = stores.create_code_session(&ws_b, "m", "p", &uuid::Uuid::new_v4().to_string())?;
        let mem_b = FileMemory::session(&mem_a.context, b.id())?;
        mem_b.store(false)?;
        std::fs::write(
            mem_b.directory.join("MEMORY.md"),
            "OTHER_PROJECT_INDEX_69C4",
        )?;
        shard.admit_prompt("old in A", None, "typed")?;
        let mut row = shard.read(|r| r.messages())?[0].clone();
        row.id = uuid::Uuid::new_v4().to_string();
        row.sort_order += 1;
        row.content = "received summary".into();
        row.is_compact_boundary = true;
        let a_project = stores
            .global()
            .conversation(shard.id())?
            .unwrap()
            .project_id
            .unwrap();
        let b_project = stores
            .global()
            .conversation(b.id())?
            .unwrap()
            .project_id
            .unwrap();
        assert_ne!(a_project, b_project);
        let header: SyncHeader = serde_json::from_value(
            json!({"id":shard.id(),"projectId":b_project,"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2099-01-01T00:00:00Z"}),
        )?;
        let fault = stores.with_fault_hook(|p| {
            anyhow::ensure!(
                p != Phase::SyncContent,
                "interrupted before scope publication"
            );
            Ok(())
        });
        let err = fault
            .sync_conversation(shard.id(), Some(&header), &[row])
            .unwrap_err();
        assert!(
            err.chain()
                .any(|cause| cause.to_string() == "interrupted before scope publication"),
            "{err:#}"
        );
        std::fs::write(mem_b.directory.join("MEMORY.md"), "EDIT_AFTER_INTERRUPTION")?;
        let reopened = Stores::open(&mem_a.context.paths.data_dir)?;
        let live = reopened.open_session(shard.id())?;
        let current = reopened
            .global()
            .conversation(live.id())?
            .unwrap()
            .project_id
            .unwrap();
        assert!(current == a_project || current == b_project);
        let (prefix, _) = replay(&live);
        assert_eq!(
            prefix.unwrap().contains("OTHER_PROJECT_INDEX_69C4"),
            current == b_project
        );
        Ok(())
    }
}
