//! Freeze resident indexes at the start of a window. Store later observations
//! only when the index set changes. Replay uses transcript order and never reads disk.
use super::{xml, FileMemory};
use crate::db::session_store::{settings::Setting, SessionDb};
use crate::services::turn_context::Entry;
use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Index {
    scope: String,
    path: PathBuf,
    hash: String,
    excerpt: String,
}

const SCOPES: [&str; 3] = ["global", "team", "project"];
const INDEX: Setting<IndexState> = Setting::new("memory.prompt.index");
const NEXT_INPUT: Setting<String> = Setting::new("memory.prompt.next-input");
const EPOCH: Setting<u64> = Setting::new("memory.prompt.epoch");
const PROFILE: Setting<String> = Setting::new("memory.prompt.profile");
const CHANGE: &str = "MEMORY.md changed.\n";
const TRUNCATED: &str = "[MEMORY.md truncated; read the full index at the path above.]\n";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct IndexState {
    #[serde(default)]
    epoch: u64,
    #[serde(default)]
    indexes: Vec<Index>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_index_path: Option<PathBuf>,
    // Frozen prefixes written by the single-project format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first: Option<String>,
}

fn index_excerpt(index: impl AsRef<[u8]>) -> String {
    let index = index.as_ref();
    let limits = crate::memory::files::IndexLimits::default();
    let lines = index.iter().filter(|&&b| b == b'\n').count()
        + usize::from(!index.is_empty() && !index.ends_with(b"\n"));
    if index.len() <= limits.bytes && lines <= limits.lines {
        return String::from_utf8_lossy(index).into_owned();
    }
    // Reserve one line for the note, including a newline when the byte cap
    // falls in the middle of a long (possibly multibyte) line.
    let line_end = index
        .iter()
        .enumerate()
        .filter(|(_, b)| **b == b'\n')
        .nth(limits.lines - 2)
        .map_or(index.len(), |(offset, _)| offset + 1);
    let byte_end = limits.bytes - TRUNCATED.len();
    let mut end = line_end.min(byte_end);
    if end == byte_end && index[end - 1] != b'\n' {
        end -= 1;
    }
    while end > 0 && index.get(end).is_some_and(|b| b & 0xc0 == 0x80) {
        end -= 1;
    }
    let mut text = String::from_utf8_lossy(&index[..end]).into_owned();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(TRUNCATED);
    text
}

fn index_key(boundary: Option<&str>) -> Setting<IndexState> {
    boundary.map_or(INDEX, |id| {
        Setting::memory_receipt(format!("prompt.index.boundary.{id}"))
    })
}

fn summary_index(id: &str) -> Setting<IndexState> {
    Setting::memory_receipt(format!("prompt.summary.{id}"))
}

fn change(id: &str) -> Setting<IndexState> {
    Setting::memory_receipt(format!("prompt.change.{id}"))
}

impl Index {
    fn block(&self) -> String {
        let path = xml(&self.path.to_string_lossy());
        let excerpt = if self.excerpt.is_empty() {
            "[Empty MEMORY.md index]".into()
        } else {
            xml(&self.excerpt)
        };
        format!(
            "<{scope}_memory>\nIndex: {path}\n{excerpt}\n</{scope}_memory>",
            scope = self.scope
        )
    }
}

impl IndexState {
    // Filter both sides of a change before computing its delta: even a
    // removal notice would disclose the former project's index path.
    fn for_project(mut self, project: Option<&Path>) -> Self {
        self.indexes
            .retain(|i| i.scope != "project" || Some(i.path.as_path()) == project);
        // Single-project receipts have no structured binding. Only trust a
        // legacy reminder whose host header identifies the active index.
        if let Some(first) = &self.first {
            if !project.is_some_and(|path| {
                first.starts_with(&format!(
                    "<system-reminder>\n<project_memory>\nIndex: {}\n",
                    xml(&path.to_string_lossy())
                ))
            }) {
                self.first = None;
            }
        }
        self
    }

    fn with_session_dir(mut self, directory: &std::path::Path) -> Self {
        if self.session_index_path.is_some() {
            self.session_index_path = Some(directory.join("MEMORY.md"));
        }
        if let Some(index) = self
            .indexes
            .iter_mut()
            .find(|index| index.scope == "session")
        {
            index.path = directory.join("MEMORY.md");
        }
        self
    }

    pub(crate) fn seal(&self, c: &Connection, id: Option<&str>) -> Result<()> {
        c.execute(
            "DELETE FROM deepseek_code_peripheral_settings WHERE key='memory.prompt.next-input'",
            [],
        )?;
        let mut frozen = self.clone();
        frozen.epoch = EPOCH.read(c)?.unwrap_or_default() + 1;
        EPOCH.write(c, &frozen.epoch)?;
        index_key(id).write(c, &frozen)
    }

    pub(crate) fn render(&self) -> Vec<String> {
        let mut blocks: Vec<_> = self.first.iter().cloned().collect();
        blocks.extend(
            self.indexes
                .iter()
                .map(Index::block)
                .chain(self.session_location())
                .map(|block| format!("<system-reminder>\n{block}\n</system-reminder>")),
        );
        blocks
    }

    fn session_location(&self) -> Option<String> {
        self.session_index_path.as_ref().map(|path| {
            format!(
                "<session_memory_location>\nIndex: {}\n</session_memory_location>",
                xml(&path.to_string_lossy())
            )
        })
    }

    fn changed(&self, previous: &Self) -> Option<String> {
        let mut blocks = Vec::new();
        for scope in SCOPES {
            let old = previous.indexes.iter().find(|i| i.scope == scope);
            let new = self.indexes.iter().find(|i| i.scope == scope);
            if new == old {
                continue;
            }
            if let Some(index) = new {
                if let Some(old) = old.filter(|old| old.path == index.path) {
                    let prior: std::collections::HashSet<_> = old.excerpt.lines().collect();
                    let added = index
                        .excerpt
                        .lines()
                        .filter(|line| !prior.contains(line))
                        .collect::<Vec<_>>()
                        .join("\n");
                    if added.is_empty() {
                        blocks.push(format!(
                            "{scope} index changed (no new rows): {}",
                            xml(&index.path.to_string_lossy())
                        ));
                    } else {
                        blocks.push(
                            Index {
                                excerpt: added,
                                ..index.clone()
                            }
                            .block(),
                        );
                    }
                } else {
                    blocks.push(index.block());
                }
            } else if let Some(index) = old {
                blocks.push(format!(
                    "{scope} index removed: {}",
                    xml(&index.path.to_string_lossy())
                ));
            }
        }
        if self.session_index_path != previous.session_index_path {
            blocks.push(
                self.session_location()
                    .unwrap_or_else(|| "Session memory disabled.".into()),
            );
        }
        (!blocks.is_empty()).then(|| {
            format!(
                "<system-reminder>\n{CHANGE}{}\n</system-reminder>",
                blocks.join("\n")
            )
        })
    }
}

/// Unlike resident indexes, profile edits never refresh the current session's prefix.
/// Check the switch before looking up even a previously frozen profile.
pub(crate) fn profile_reminder(shard: &SessionDb, enabled: bool) -> Result<Option<String>> {
    if !enabled {
        return Ok(None);
    }
    if let Some(block) = shard.read(|r| r.setting(PROFILE))? {
        return Ok(Some(block));
    }
    let stores = shard.scoped_stores();
    let root = stores.data_dir();
    let path = xml(&super::profile_path(root).to_string_lossy());
    let excerpt = match super::read_profile(root) {
        Ok(text) if text.is_empty() => "[Empty profile]".into(),
        Ok(text) => xml(&text),
        Err(error) => {
            tracing::warn!(%error, "Skipping unreadable profile memory");
            "[Profile not loaded]".into()
        }
    };
    let block = format!("<system-reminder>\n<profile_memory>\nFile: {path}\n{excerpt}\n</profile_memory>\n</system-reminder>");
    shard.write(|w| {
        if let Some(existing) = w.setting(PROFILE)? {
            return Ok(Some(existing));
        }
        w.set_setting(PROFILE, &block)?;
        Ok(Some(block.clone()))
    })
}

pub(crate) fn freeze_empty_boundary(tx: &Connection, id: &str) -> Result<()> {
    index_key(Some(id)).write(tx, &IndexState::default())
}

pub(crate) const INDEX_HISTORY: &str = "WITH history(id,pos,seq,tool,tool_seq,part,boundary) AS (
    SELECT m.id,m.sort_order,m.rowid,-1,0,0,m.is_compact_boundary FROM deepseek_code_messages m
    WHERE m.role='user'
    UNION ALL
    SELECT json_extract(j.value,'$.message_id'),m.sort_order,m.rowid,t.sort_order,t.rowid,j.key,0
    FROM deepseek_code_messages m JOIN deepseek_code_tool_calls t ON t.message_id=m.id
    JOIN deepseek_code_tool_queued_inputs q ON q.tool_call_id=t.id JOIN json_each(q.inputs_json) j
    WHERE m.role='assistant' AND json_extract(j.value,'$.prompt_origin')='typed'
    AND NOT EXISTS(SELECT 1 FROM deepseek_code_tool_call_origins n WHERE n.tool_call_id=t.id)
)";

fn latest(tx: &Connection) -> Result<Option<IndexState>> {
    use rusqlite::OptionalExtension;
    // Retained inputs can sort after a newer partial boundary. Its epoch
    // supersedes all earlier observations even in that retained suffix.
    let sql = format!("{INDEX_HISTORY} SELECT p.value FROM history h JOIN deepseek_code_peripheral_settings p ON
        p.key=CASE WHEN h.boundary THEN 'memory.prompt.index.boundary.' ELSE 'memory.prompt.change.' END || h.id
        ORDER BY coalesce(json_extract(p.value,'$.epoch'),0) DESC,h.pos DESC,h.seq DESC,h.tool DESC,h.tool_seq DESC,h.part DESC LIMIT 1");
    let value: Option<String> = tx.query_row(&sql, [], |r| r.get(0)).optional()?;
    let prefix = INDEX.read(tx)?;
    match value {
        Some(raw) => {
            let state: IndexState = serde_json::from_str(&raw)?;
            Ok(Some(
                prefix.filter(|p| p.epoch > state.epoch).unwrap_or(state),
            ))
        }
        None => Ok(prefix),
    }
}

pub(crate) fn copy_prefix(
    src: &Connection,
    dst: &Connection,
    session: &std::path::Path,
) -> Result<()> {
    if let Some(epoch) = EPOCH.read(src)? {
        EPOCH.write(dst, &epoch)?;
    }
    if let Some(state) = INDEX.read(src)? {
        INDEX.write(dst, &state.with_session_dir(session))?;
    }
    Ok(())
}

pub(crate) fn copy_message(
    src: &Connection,
    dst: &Connection,
    old: &str,
    new: &str,
    session: &std::path::Path,
) -> Result<()> {
    dst.execute("INSERT OR REPLACE INTO deepseek_code_peripheral_settings(key,value) SELECT 'prompt.pending.'||?1,'true' WHERE ?2",rusqlite::params![new,src.prepare_cached("SELECT 1 FROM deepseek_code_peripheral_settings WHERE key='prompt.pending.'||?1 OR (key='memory.prompt.message.'||?1 AND json_extract(value,'$.pending')=1)")?.exists([old])?])?;
    for (from, to) in [
        (change(old), change(new)),
        (summary_index(old), summary_index(new)),
        (index_key(Some(old)), index_key(Some(new))),
    ] {
        if let Some(state) = from.read(src)? {
            to.write(dst, &state.with_session_dir(session))?;
        }
    }
    Ok(())
}

pub(crate) struct Admission {
    memory: FileMemory,
    config: crate::memory::MemoryConfig,
    team: Option<PathBuf>,
    session_dir: PathBuf,
    stage: Option<PathBuf>,
}

impl Admission {
    fn context(stores: crate::db::session_store::Stores) -> Result<super::ServiceContext> {
        Ok(super::ServiceContext {
            paths: crate::runtime::RuntimePaths::new(stores.data_dir().into())?,
            credentials: std::sync::Arc::new(crate::services::EnvironmentCredentials),
            db: std::sync::Arc::new(stores),
        })
    }

    pub(crate) fn session(shard: &SessionDb) -> Result<Self> {
        let context = Self::context(shard.scoped_stores())?;
        let config = super::config(&context)?;
        let memory = memory_for_prompt(&context, shard)?;
        Ok(Self {
            memory,
            stage: None,
            team: if config.team_enabled {
                super::team_directory(&context.paths.data_dir, shard.id())?
            } else {
                None
            },
            config,
            session_dir: shard.memory_directory(),
        })
    }

    pub(crate) fn starting(
        stores: &crate::db::session_store::Stores,
        roots: &[std::path::PathBuf],
        owner: &str,
        session_id: &str,
        session_dir: PathBuf,
        creation_config: Option<crate::memory::MemoryConfig>,
    ) -> Result<Self> {
        let context = Self::context(stores.clone())?;
        let scope = if super::private_roots(roots) {
            super::MemoryScope::private(owner)?
        } else {
            super::MemoryScope::project(roots, true)?
        };
        let (config, memory) = match creation_config {
            Some(config) => (
                config,
                FileMemory::from_active_scope(&context, scope, None)?,
            ),
            None => (
                super::config(&context)?,
                FileMemory::new(&context, scope, None)?,
            ),
        };
        Ok(Self {
            memory,
            stage: None,
            team: if config.team_enabled {
                super::team_directory(&context.paths.data_dir, session_id)?
            } else {
                None
            },
            config,
            session_dir,
        })
    }

    pub(crate) fn staged_session(mut self, stage: PathBuf) -> Self {
        self.stage = Some(stage);
        self
    }

    pub(crate) fn frozen_index(&self) -> Result<IndexState> {
        let mut current = self.snapshot(false)?;
        if self.config.session_enabled {
            current.session_index_path = Some(self.session_dir.join("MEMORY.md"));
        }
        Ok(current)
    }

    pub(crate) fn freeze_summary(&self, tx: &Connection, id: &str) -> Result<()> {
        summary_index(id).write(tx, &self.snapshot(true)?)
    }

    fn snapshot(&self, session_only: bool) -> Result<IndexState> {
        let mut current = IndexState::default();
        let memory = &self.memory;
        let data = memory.context.paths.data_dir.canonicalize()?;
        for (scope, directory) in
            memory.directories(self.team.as_deref(), None, &self.session_dir)?
        {
            if session_only != (scope == "session")
                || !match scope {
                    "global" => self.config.global_enabled,
                    "team" => self.config.team_enabled,
                    "project" => self.config.project_enabled,
                    "session" => self.config.session_enabled,
                    _ => false,
                }
            {
                continue;
            }
            let observed = crate::memory::files::resident_index(
                &data,
                if scope == "session" {
                    self.stage.as_ref().unwrap_or(&directory)
                } else {
                    &directory
                },
            )?;
            if session_only && observed.is_none() {
                continue;
            }
            let (raw, hash) = observed.unwrap_or_default();
            current.indexes.push(Index {
                scope: scope.into(),
                path: directory.join("MEMORY.md"),
                hash,
                excerpt: index_excerpt(&raw),
            });
        }
        Ok(current)
    }

    pub(crate) fn freeze(&self, tx: &Connection, boundary: Option<&str>) -> Result<()> {
        let current = self.frozen_index()?;
        match boundary {
            Some(id) => current.seal(tx, Some(id)),
            None => INDEX.write(tx, &current),
        }
    }

    /// Only the first prompt takes a snapshot on admission. Later admissions
    /// identify where to put the next request's single change reminder.
    pub(crate) fn admit(&self, tx: &Connection, id: &str) -> Result<()> {
        if latest(tx)?.is_none() {
            return self.freeze(tx, None);
        }
        NEXT_INPUT.write(tx, &id.to_owned())
    }

    // Some API callers supply history directly instead of using durable admission.
    // Freeze their first prefix before rendering; a subsequent reload would
    // otherwise replace the supplied messages with the (possibly empty) shard.
    pub(crate) fn ensure_first_prefix(shard: &SessionDb) -> Result<()> {
        if shard.read(|r| Ok(r.setting(INDEX)?.is_none()))? {
            let snapshot = Self::session(shard)?.frozen_index()?;
            shard.write(|w| {
                if w.setting(INDEX)?.is_none() {
                    w.set_setting(INDEX, &snapshot)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(crate) fn refresh(shard: &SessionDb) -> Result<(bool, bool, Option<PathBuf>)> {
        let indexes = Self::session(shard)?;
        let changed = shard.write(|w| w.refresh_resident_indexes(&indexes))?;
        Ok((
            changed,
            indexes.config.profile_enabled,
            indexes.memory.prompt_project_index(),
        ))
    }

    pub(crate) fn refresh_request(
        &self,
        tx: &Connection,
        mut append: impl FnMut() -> Result<String>,
    ) -> Result<bool> {
        let current = self.frozen_index()?;
        let anchor = NEXT_INPUT.read(tx)?;
        if anchor.is_some() {
            tx.execute(
                "DELETE FROM deepseek_code_peripheral_settings WHERE key='memory.prompt.next-input'",
                [],
            )?;
        }
        let Some(previous) = latest(tx)? else {
            INDEX.write(tx, &current)?;
            return Ok(!current.indexes.is_empty() || current.session_index_path.is_some());
        };
        let previous = previous.for_project(self.memory.prompt_project_index().as_deref());
        if current.indexes == previous.indexes
            && current.session_index_path == previous.session_index_path
            && previous.first.is_none()
        {
            return Ok(false);
        }
        // Sync or rewind may have removed the latest admitted input.
        let mut visible = tx.prepare_cached(&format!(
            "{INDEX_HISTORY} SELECT 1 FROM history WHERE id=?1 AND NOT boundary"
        ))?;
        let id = match anchor {
            Some(id) if visible.exists([&id])? => id,
            _ => append()?,
        };
        let mut current = current;
        current.epoch = EPOCH.read(tx)?.unwrap_or_default();
        change(&id).write(tx, &current)?;
        Ok(true)
    }
}

#[cfg(test)]
pub(crate) fn replay(
    shard: &SessionDb,
    boundary: Option<&str>,
    messages: &[Value],
) -> Result<(Vec<String>, Vec<Entry>)> {
    let project = project_index(shard)?;
    shard.read(|r| replay_at(r, boundary, messages, project.as_deref()))
}

/// Resolve the live binding before opening the transaction used for replay.
pub(crate) fn project_index(shard: &SessionDb) -> Result<Option<PathBuf>> {
    let context = Admission::context(shard.scoped_stores())?;
    let memory = memory_for_prompt(&context, shard)?;
    Ok(memory.prompt_project_index())
}

// Only the running executor can suspend its own prompt's project indexes.
// Startup, peer trust, project-memory tools and other sessions stay strict.
tokio::task_local! {
    pub(crate) static REMOVED_WORKSPACE: std::cell::RefCell<Option<(Vec<PathBuf>, FileMemory)>>;
}

fn memory_for_prompt(context: &super::ServiceContext, shard: &SessionDb) -> Result<FileMemory> {
    let error = match FileMemory::from_session(context, shard.clone(), None) {
        Ok(memory) => return Ok(memory),
        Err(error) => error,
    };
    let paused = REMOVED_WORKSPACE.try_with(|slot| {
        let slot = slot.borrow();
        let (removed, memory) = slot.as_ref()?;
        let bound = memory.session.as_ref()?;
        if bound.incarnation() != shard.incarnation() || bound.id() != shard.id() {
            return None;
        }
        // Preserve archived/untrusted project errors and canonical checks for
        // surviving folders. A fallback cwd is never a project-memory scope.
        let (_, workspace) = shard.inspect_with_removed_roots(removed).ok()?;
        match workspace {
            crate::db::session_store::ResumedWorkspace::Missing { missing_path, .. }
                if removed.contains(&missing_path) =>
            {
                Some(memory.clone())
            }
            _ => None,
        }
    });
    paused.ok().flatten().ok_or(error)
}

impl FileMemory {
    pub(crate) fn suspend_removed_workspace(&mut self, removed: Vec<PathBuf>) {
        let _ = REMOVED_WORKSPACE.try_with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(path) = removed.first() else {
                *slot = None;
                return;
            };
            if slot.as_ref().is_some_and(|(paths, _)| *paths == removed) {
                return;
            }
            self.suspension = Some(format!(
                "Project memory is paused: {} was removed",
                path.display()
            ));
            *slot = Some((removed, self.clone()));
        });
    }

    pub(crate) fn prompt_project_index(&self) -> Option<PathBuf> {
        self.suspension
            .is_none()
            .then(|| self.directory.join("MEMORY.md"))
    }
}

/// The last observed set in this precise view, including a cut used by a
/// summary request. Repacking a saved request must never observe newer files.
pub(crate) fn visible_indexes(
    r: &crate::db::session_store::SessionRead<'_>,
    boundary: Option<&str>,
    messages: &[Value],
    project: Option<&Path>,
) -> Result<Vec<String>> {
    let prefix = r.setting(index_key(boundary))?.unwrap_or_default();
    for id in messages.iter().rev().filter_map(|m| m["id"].as_str()) {
        if let Some(state) = r.setting(change(id))?.filter(|s| s.epoch >= prefix.epoch) {
            return Ok(state.for_project(project).render());
        }
    }
    Ok(prefix.for_project(project).render())
}

pub(crate) fn replay_at(
    r: &crate::db::session_store::SessionRead<'_>,
    boundary: Option<&str>,
    messages: &[Value],
    project: Option<&Path>,
) -> Result<(Vec<String>, Vec<Entry>)> {
    let mut state = r
        .setting(index_key(boundary))?
        .unwrap_or_default()
        .for_project(project);
    let prefix = state.render();
    let mut entries = Vec::new();
    for row in messages.iter().filter(|m| m["role"] == "user") {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        if let Some(summary) = r
            .setting(summary_index(id))?
            .map(|s| s.for_project(project))
            .filter(|summary| {
                row["provider_content"]["compaction"] != true
                    || summary
                        .indexes
                        .iter()
                        .any(|index| !index.excerpt.is_empty())
            })
        {
            // A summary whose indexes render nothing adds no context to replay.
            let blocks = summary.render();
            if !blocks.is_empty() {
                entries.push(Entry {
                    key: format!("before-message:{id}"),
                    occurrence: 0,
                    blocks,
                    skill: None,
                });
            }
        }
        if let Some(next) = r
            .setting(change(id))?
            .filter(|next| next.epoch >= state.epoch)
        {
            let next = next.for_project(project);
            if let Some(block) = next.changed(&state) {
                entries.push(Entry {
                    key: format!("message:{id}"),
                    occurrence: 0,
                    blocks: vec![block],
                    skill: None,
                });
            }
            state = next;
        }
    }
    Ok((prefix, entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resident_indexes_replay_only_the_current_project_without_rewriting_receipts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let workspace = dir.path().join("project");
        std::fs::create_dir(&workspace)?;
        let ctx = crate::services::session_messages::context(&dir.path().join("runtime"))?;
        let shard =
            ctx.db
                .create_code_session(&workspace, "m", "p", &uuid::Uuid::new_v4().to_string())?;
        let snapshot = |binding: &str, row: &str| IndexState {
            indexes: [("global", "shared"), ("team", "team"), ("project", binding)]
                .into_iter()
                .map(|(scope, directory)| Index {
                    scope: scope.into(),
                    path: Path::new(directory).join("MEMORY.md"),
                    hash: row.into(),
                    excerpt: format!("{directory}-{row}"),
                })
                .collect(),
            session_index_path: Some("session/MEMORY.md".into()),
            ..IndexState::default()
        };
        for boundary in [None, Some("boundary")] {
            shard.write(|w| {
                w.set_setting(index_key(boundary), &snapshot("former", "first"))?;
                w.set_setting(change("one"), &snapshot("former", "edited"))?;
                w.set_setting(summary_index("one"), &snapshot("former", "summary"))?;
                w.set_setting(change("two"), &snapshot("next", "rebound"))
            })?;
            let messages = [
                serde_json::json!({"role":"user", "id":"one", "content":"keep former-first"}),
                serde_json::json!({"role":"user", "id":"two", "content":"keep next-rebound"}),
            ];
            for project in [
                None,
                Some(Path::new("next/MEMORY.md")),
                Some(Path::new("former/MEMORY.md")),
            ] {
                shard.read(|r| {
                    let (prefix, changes) = replay_at(r, boundary, &messages, project)?;
                    let blocks = prefix
                        .into_iter()
                        .chain(changes.into_iter().flat_map(|c| c.blocks))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let former = project == Some(Path::new("former/MEMORY.md"));
                    let former_path = Path::new("former").join("MEMORY.md");
                    for marker in [
                        "former-first",
                        "former-edited",
                        "former-summary",
                        former_path.to_str().unwrap(),
                    ] {
                        assert_eq!(blocks.contains(marker), former, "{marker}: {blocks}");
                    }
                    assert_eq!(
                        blocks.contains("next-rebound"),
                        project == Some(Path::new("next/MEMORY.md"))
                    );
                    for marker in [
                        "shared-first",
                        "shared-edited",
                        "team-summary",
                        "session_memory_location",
                    ] {
                        assert!(blocks.contains(marker));
                    }
                    let summary_cut =
                        visible_indexes(r, boundary, &messages[..1], project)?.join("\n");
                    assert_eq!(summary_cut.contains("former-edited"), former);
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    #[test]
    fn profile_memory_freezes_on_first_enabled_request_across_resume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("runtime");
        let ws = dir.path().join("project");
        std::fs::create_dir(&ws)?;
        let ctx = crate::services::session_messages::context(&root)?;
        let new_session = || {
            ctx.db
                .create_code_session(&ws, "m", "p", &uuid::Uuid::new_v4().to_string())
        };
        let first = new_session()?;
        let file = super::super::profile_path(&root);
        assert_eq!(file, root.join("memory/profile/MEMORY.md"));
        assert!(profile_reminder(&first, false)?.is_none());
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(&file, "A < B\n[More](extra.md)")?;
        std::fs::write(file.with_file_name("extra.md"), "private detail")?;
        let original = profile_reminder(&first, true)?.unwrap();
        assert!(original.contains("A &lt; B\n[More](extra.md)"));
        assert!(!original.contains("private detail"));
        std::fs::write(&file, "edited profile")?;
        let resumed = crate::db::session_store::Stores::open(&root)?.open_session(first.id())?;
        assert!(profile_reminder(&resumed, false)?.is_none());
        assert_eq!(profile_reminder(&resumed, true)?, Some(original));
        assert!(profile_reminder(&new_session()?, true)?
            .unwrap()
            .contains("edited profile"));
        std::fs::write(&file, "x".repeat(2001))?;
        assert!(profile_reminder(&new_session()?, true)?
            .unwrap()
            .contains("[Profile not loaded]"));
        Ok(())
    }

    #[test]
    fn memory_index_keeps_exact_limits_and_marks_both_overflows() {
        let lines = "line\n".repeat(200);
        assert_eq!(index_excerpt(&lines), lines);
        let overflow = index_excerpt(&(lines + "hidden\n"));
        assert_eq!(overflow.lines().count(), 200);
        assert!(overflow.ends_with(TRUNCATED));
        assert!(!overflow.contains("hidden"));

        let bytes = "é".repeat(12799) + "a\n";
        assert_eq!(bytes.len(), 25 * 1024);
        assert_eq!(index_excerpt(&bytes), bytes);
        let overflow = index_excerpt(&("é\n".to_owned() + &bytes));
        assert!(overflow.starts_with("é\n") && overflow.ends_with(TRUNCATED));
        assert!((25 * 1024 - 4..=25 * 1024).contains(&overflow.len()));
        let invalid = vec![0xff; 25 * 1024];
        assert!(!index_excerpt(&invalid).contains(TRUNCATED));
    }
}
