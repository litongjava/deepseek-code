//! Short-lived repository selection for services whose public methods take a session ID.
use super::{SessionDb, Stores};
use crate::db::DbManager;
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use std::sync::Arc;

/// When, and against which model, the provider last saw this conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastRequest {
    pub started_at_ms: i64,
    pub provider_id: String,
    pub model: String,
    /// The provider reported reading or writing a cached prefix.
    pub cached: bool,
}

pub trait SessionAccess {
    fn select_session<'a>(&'a self, id: &'a str) -> Result<SessionRepository<'a>>;
}
pub struct SessionRepository<'a>(pub(super) Backend<'a>);
pub(super) enum Backend<'a> {
    Admitted(SessionDb),
    Shared(&'a DbManager, &'a str),
}
impl SessionAccess for Stores {
    fn select_session<'a>(&'a self, id: &'a str) -> Result<SessionRepository<'a>> {
        Ok(SessionRepository(Backend::Admitted(self.open_session(id)?)))
    }
}
impl SessionAccess for SessionDb {
    fn select_session<'a>(&'a self, id: &'a str) -> Result<SessionRepository<'a>> {
        ensure!(
            self.id() == id,
            "Session handle does not own the requested history"
        );
        Ok(SessionRepository(Backend::Admitted(self.clone())))
    }
}
impl SessionAccess for super::ExecutorHistory {
    fn select_session<'a>(&'a self, id:&'a str) -> Result<SessionRepository<'a>> {
        ensure!(id==self.id(), "Executor history belongs to another session");
        match self {
            Self::Session(shard) => shard.select_session(id),
            Self::Shared(db, _) => db.select_session(id),
        }
    }
}
impl SessionAccess for DbManager {
    fn select_session<'a>(&'a self, id: &'a str) -> Result<SessionRepository<'a>> {
        Ok(SessionRepository(Backend::Shared(self, id)))
    }
}
impl<D: SessionAccess> SessionAccess for Arc<D> {
    fn select_session<'a>(&'a self, id: &'a str) -> Result<SessionRepository<'a>> {
        self.as_ref().select_session(id)
    }
}

impl SessionDb {
    pub(crate) fn data_dir(&self) -> &std::path::Path {
        self.stores.data_dir()
    }

    pub fn repository(&self) -> SessionRepository<'static> {
        SessionRepository(Backend::Admitted(self.clone()))
    }
}

impl SessionRepository<'_> {
    pub(crate) fn selected_shard(&self) -> Option<&SessionDb> {
        match &self.0 {
            Backend::Admitted(shard) => Some(shard),
            Backend::Shared(_, _) => None,
        }
    }

    pub(super) fn read<T>(&self, body: impl FnOnce(&Connection, &str) -> Result<T>) -> Result<T> {
        match &self.0 {
            Backend::Admitted(s) => s.read(|r| body(r.0, s.id())),
            Backend::Shared(db, id) => db.with_conn(|c| body(c, id))?,
        }
    }
    pub(super) fn write<T>(
        &self,
        label: &str,
        mut body: impl FnMut(&Connection, &str) -> Result<T>,
    ) -> Result<T> {
        match &self.0 {
            Backend::Admitted(s) => s.write_named(label, |w| body(w.0, s.id())),
            Backend::Shared(db, id) => db.with_conn(|c| {
                crate::db::write_tx(c, label, super::WRITE_DEADLINE, |tx| body(tx, id))
            })?,
        }
    }
}

impl SessionRepository<'_> {
    pub(crate) fn saved_mode(&self) -> Result<Option<crate::permissions::PermissionMode>> {
        self.read(|c, id| {
            super::state::local(c, &format!("cli.permission-mode.{id}"))?
                .map(|s| crate::services::session_permission_mode::parse(&s))
                .transpose()
        })
    }
    pub(crate) fn saved_plan_origin(&self) -> Result<bool> {
        self.read(|c, id| {
            Ok(
                super::state::local(c, &format!("plan.return-bypass.{id}"))?.as_deref()
                    == Some("true"),
            )
        })
    }
    /// The in-memory policy changes under the manager lock only if SQLite commits.
    pub(crate) fn commit_mode(
        &self,
        manager: &crate::permissions::PermissionManager,
        mode: crate::permissions::PermissionMode,
    ) -> Result<()> {
        let label = "session permission mode";
        let deadline = crate::db::STARTUP_WRITE_DEADLINE;
        let commit =
            |tx: rusqlite::Transaction<'_>| manager.commit_mode_update(mode, || Ok(tx.commit()?));
        match &self.0 {
            Backend::Admitted(s) => {
                let _guard = s.stores.key_lock(&s.key, false, false)?;
                s.write_locked_with_commit(
                    label,
                    deadline,
                    false,
                    |w| w.set_agent_mode_from(mode, manager.get_mode(), manager.bypass_available()),
                    commit,
                )
            }
            Backend::Shared(db, id) => db.with_conn(|c| {
                crate::db::write_tx_with_commit(c, label, deadline, |tx| {
                    super::state::save_agent_mode(
                        &tx,
                        id,
                        mode,
                        manager.get_mode(),
                        manager.bypass_available(),
                    )?;
                    commit(tx)
                })
            })?,
        }
    }
}

impl SessionRepository<'_> {
    fn preference_key<T>(&self, key: &super::settings::Setting<T>) -> Result<String> {
        let name = key.name.as_ref();
        if let Backend::Shared(_, id) = &self.0 {
            let legacy = match name {
                "cli.display" | "cli.ide" | "cli.permissions" | "cli.session"
                | "cli.live-requests" | "cli.restart-request" | "microcompact"
                | "agent-description" | "fork-of" => {
                    format!("{name}.{id}")
                }
                "delegation.progress" => format!("delegation.{id}"),
                "session-start-context" | "lifecycle-instructions" => format!("{name}:{id}"),
                "lifecycle-instructions.boundary" => {
                    format!("lifecycle-instructions:{id}:boundary")
                }
                "entered-worktree" => format!("entered-worktree.{id}"),
                _ => key
                    .legacy
                    .as_ref()
                    .map(|suffix| format!("lifecycle-config:{id}:{suffix}"))
                    .context("Unsupported session preference")?,
            };
            return Ok(legacy);
        }
        Ok(name.into())
    }
    pub(crate) fn permission_rules(&self)->Result<std::collections::HashMap<String,crate::permissions::rules::PermissionAction>> {
        let key=self.preference_key(&super::settings::PERMISSIONS)?;
        let raw=self.read(|c,_|super::state::local(c,&key))?;
        Ok(raw.map(|s|serde_json::from_str(&s)).transpose().context("Stored session permission rules are invalid")?.unwrap_or_default())
    }
    pub fn preference<T: serde::de::DeserializeOwned>(
        &self,
        key: super::settings::Setting<T>,
    ) -> Result<Option<T>> {
        let name = self.preference_key(&key)?;
        let raw = self.read(|c, _| super::state::local(c, &name))?;
        Ok(raw
            .map(|v| serde_json::from_str::<Option<T>>(&v))
            .transpose()?
            .flatten())
    }
    pub fn set_preference<T: serde::Serialize>(
        &self,
        key: super::settings::Setting<T>,
        value: Option<&T>,
    ) -> Result<()> {
        let name = self.preference_key(&key)?;
        let value = value.map(serde_json::to_string).transpose()?;
        self.write("save session preference", |c, _| match &value {
            Some(value) => super::state::set_local(c, &name, value),
            None => {
                c.execute("DELETE FROM deepseek_code_peripheral_settings WHERE key=?1", [&name])?;
                Ok(())
            }
        })
    }

    pub fn messages(&self) -> Result<Vec<crate::db::message_repo::MessageRow>> {
        self.read(crate::db::message_repo::get_messages_by_conversation)
    }

    /// The newest completed model request this session sent itself.
    pub fn last_model_request(&self) -> Result<Option<LastRequest>> {
        use rusqlite::OptionalExtension;
        self.read(|c, id| {
            Ok(c.prepare_cached(
                "SELECT started_at_ms,provider_id,model,
                    coalesce(cache_read_tokens,0)+coalesce(cache_write_tokens,0)>0
                 FROM deepseek_code_model_requests
                 WHERE conversation_id=?1 AND origin_session IS NULL AND status='completed'
                    AND request_number>0 AND started_at_ms IS NOT NULL
                 ORDER BY started_at_ms DESC,rowid DESC LIMIT 1",
            )?
            .query_row([id], |row| {
                Ok(LastRequest {
                    started_at_ms: row.get(0)?,
                    provider_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    model: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    cached: row.get(3)?,
                })
            })
            .optional()?)
        })
    }

    pub fn active_history_size(&self) -> Result<(usize, usize)> {
        self.active_history_since(None, None)?
            .context("Missing active history")
    }

    /// Count all active messages, but only size the part not already included in
    /// the request's input. A concurrent boundary change can remove the anchor.
    pub(crate) fn active_history_since(
        &self,
        request: Option<&str>,
        reply_bytes: Option<usize>,
    ) -> Result<Option<(usize, usize)>> {
        use crate::services::compaction::microcompact::{
            cleared_result_len, MICROCOMPACT_MIN_CHARS,
        };
        use rusqlite::OptionalExtension;

        let microcompact = self.preference(super::settings::MICROCOMPACT)?;
        self.read(|c, id| {
            let boundary: Option<(String, i64, i64)> = c
                .prepare_cached(
                    "SELECT id, sort_order, rowid FROM deepseek_code_messages
                     WHERE conversation_id=?1 AND is_compact_boundary=1
                     ORDER BY sort_order DESC, rowid DESC LIMIT 1",
                )?
                .query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .optional()?;
            let boundary_id = boundary.as_ref().map(|(bid, _, _)| bid.as_str()).unwrap_or("");
            let cleared_results = microcompact
                .as_ref()
                .filter(|state| state.boundary == boundary_id)
                .map(|state| state.cleared_results)
                .unwrap_or(0);
            let cleared_len = cleared_result_len(match &self.0 {
                Backend::Admitted(shard) => shard.data_dir(),
                Backend::Shared(db, _) => db.data_dir(),
            });

            let mut msg_query = c.prepare_cached(
                "WITH boundary AS (SELECT sort_order,rowid AS sequence FROM deepseek_code_messages WHERE conversation_id=?1 AND is_compact_boundary=1 ORDER BY sort_order DESC,rowid DESC LIMIT 1)
                 SELECT m.id, length(CAST(coalesce(m.model_content,m.content) AS BLOB)),
                        (SELECT t.seq FROM deepseek_code_message_trajectory_requests t
                         WHERE t.message_id=m.id AND t.request_id=?2)
                 FROM deepseek_code_messages m WHERE m.conversation_id=?1 AND (NOT EXISTS(SELECT 1 FROM boundary) OR
                     (m.sort_order,m.rowid)>=(SELECT sort_order,sequence FROM boundary))
                 ORDER BY m.sort_order ASC, m.rowid ASC",
            )?;
            let mut tool_query = c.prepare_cached(
                "SELECT length(CAST(t.name AS BLOB)), coalesce(length(CAST(t.input AS BLOB)),0),
                        coalesce(length(CAST(coalesce(t.model_output,t.output) AS BLOB)),0),
                        t.model_output IS NULL AND t.name != 'Read', t.request_id IS ?2
                 FROM deepseek_code_tool_calls t WHERE t.message_id=?1 AND NOT EXISTS (
                     SELECT 1 FROM deepseek_code_tool_call_origins o WHERE o.tool_call_id=t.id)
                 ORDER BY t.sort_order ASC, t.rowid ASC",
            )?;

            let mut msg_rows = msg_query.query((id, request))?;
            let (mut count, mut size, mut slot) = (0usize, 0usize, 0usize);
            let mut reached = request.is_none();
            while let Some(row) = msg_rows.next()? {
                count += 1;
                let step: Option<i64> = row.get(2)?;
                let anchor = step.is_some();
                reached |= anchor;
                if !reached && slot >= cleared_results {
                    continue;
                }
                let message_id: String = row.get(0)?;
                if reached {
                    // Earlier narration in a multi-step assistant row was already
                    // sent alongside the previous tool results.
                    let content_len = match step {
                        Some(seq) if seq > 0 => reply_bytes.unwrap_or(row.get(1)?),
                        _ => row.get(1)?,
                    };
                    size = size.saturating_add(content_len);
                }
                let mut tool_rows = tool_query.query((&message_id, request))?;
                while let Some(trow) = tool_rows.next()? {
                    let cleared = slot < cleared_results;
                    slot += 1;
                    // A single assistant message can span many model requests.
                    if !reached || (anchor && !trow.get::<_, bool>(4)?) {
                        continue;
                    }
                    let name_len: usize = trow.get(0)?;
                    let input_len: usize = trow.get(1)?;
                    let output_len: usize = trow.get(2)?;
                    let effective_output = if cleared && output_len > MICROCOMPACT_MIN_CHARS {
                        cleared_len
                    } else if trow.get::<_, bool>(3)? {
                        // Ordinary results are previewed; Read and stored overrides
                        // already have their own budgets. Never spill from a size query.
                        output_len.min(crate::performance::MODEL_TOOL_OUTPUT_BYTES)
                    } else {
                        output_len
                    };
                    size = size
                        .saturating_add(name_len)
                        .saturating_add(input_len)
                        .saturating_add(effective_output);
                }
            }
            Ok(reached.then_some((count, size)))
        })
    }
}

impl SessionRepository<'_> {
    pub(crate) fn plan_boundary(&self) -> Result<Option<String>> {
        match &self.0 {
            Backend::Admitted(s) => s.read(|r| r.approved_plan_boundary()),
            Backend::Shared(_, _) => {
                self.read(crate::services::plan_approval::latest_boundary_conn)
            }
        }
    }

    pub(crate) fn accept_plan(
        &self,
        text: &str,
        reset: bool,
        transition: Option<(
            &crate::permissions::PermissionManager,
            crate::permissions::manager::ModeSnapshot,
            crate::permissions::PermissionMode,
        )>,
    ) -> Result<Option<String>> {
        use crate::services::{permission_authority, session_permission_mode};
        let label = "commit plan decision";
        let commit = |tx: rusqlite::Transaction<'_>| {
            if let Some((manager, expected, mode)) = transition {
                manager.commit_mode_transition(expected, mode, || Ok(tx.commit()?))
            } else {
                Ok(tx.commit()?)
            }
        };
        let policy = |c: &Connection, id: &str| -> Result<()> {
            if let Some((_, _, mode)) = transition {
                super::state::set_local(
                    c,
                    &format!("cli.permission-mode.{id}"),
                    session_permission_mode::name(mode),
                )?;
                permission_authority::record_conn(
                    c,
                    id,
                    permission_authority::Source::ApprovedPlan,
                    &serde_json::json!(text),
                )?;
            }
            Ok(())
        };
        match &self.0 {
            Backend::Admitted(s) => {
                let _locks=s.stores.key_lock(&s.key,false,false)?;
                let memory = reset.then(|| crate::services::memory_files::prompt::Admission::session(s)).transpose()?;
                s.write_locked_with_commit(label,super::WRITE_DEADLINE,false,|w|{
                    let message=memory.as_ref().map(|memory|w.plan_marker(text, memory)).transpose()?;
                    policy(w.0,w.1)?;
                    Ok(message)
                },commit)
            }
            Backend::Shared(db,id) => db.with_conn(|c|crate::db::write_tx_with_commit(c,label,super::WRITE_DEADLINE,|tx|{
                let message=if reset {
                    anyhow::ensure!(crate::db::conversation_repo::conversation_metadata(&tx,id)?.is_some(),"Plan session not found");
                    let order=tx.query_row("SELECT coalesce(max(sort_order),-1)+1 FROM deepseek_code_messages WHERE conversation_id=?1",[id],|r|r.get(0))?;
                    let message=super::boundary::create(&tx,id,order,text,super::boundary::Kind::ApprovedPlan,super::boundary::Storage::Shared)?;
                    crate::db::conversation_repo::increment_message_count(&tx,id)?;
                    super::state::set_local(&tx,&format!("plan.context_boundary.{id}"),&serde_json::json!({"boundary_id":message}).to_string())?;
                    Some(message)
                }else{None};
                policy(&tx,id)?;
                commit(tx)?;
                Ok(message)
            }))?,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::db::message_repo::ToolCallRow;
    use crate::db::session_store::settings::{Microcompact, MICROCOMPACT};
    use crate::runtime::{RuntimePaths, SessionStore};
    use crate::services::compaction::replay_saved_microcompact;

    #[test]
    fn active_history_size_respects_microcompact_cleared_tool_results() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = RuntimePaths::new(dir.path().join("data")).unwrap();
        let stores = paths.open_database().unwrap();
        let session_store = SessionStore::new(stores.clone());
        let id = session_store.create(&workspace, "test-model", "test-provider").unwrap();

        let big_output = "x".repeat(30_000);
        let session = stores.open_session(&id).unwrap();
        session
            .write(|w| {
                let _ = w.append("user", "hello")?;
                let assistant_id = w.append("assistant", "checking")?;
                for i in 0..3 {
                    w.tool(
                        &ToolCallRow {
                            id: format!("call-{i}"),
                            message_id: assistant_id.clone(),
                            name: "Read".into(),
                            input: Some("{}".into()),
                            output: Some(big_output.clone()),
                            is_error: false,
                            sort_order: i,
                        },
                        None,
                    )?;
                }
                Ok(())
            })
            .unwrap();

        let repo = session.repository();
        let (count_before, bytes_before) = repo.active_history_size().unwrap();
        assert_eq!(count_before, 2);
        assert!(bytes_before > 90_000, "raw size should include all 3 big outputs: {bytes_before}");

        repo.set_preference(
            MICROCOMPACT,
            Some(&Microcompact {
                through: 2,
                cleared_results: 2,
                boundary: String::new(),
            }),
        )
        .unwrap();

        let (count_after, bytes_after) = repo.active_history_size().unwrap();
        assert_eq!(count_after, 2);
        let directory = session.data_dir().join("cache").join("tool-outputs");
        assert!(!directory.exists(), "usage estimation must not write files");
        let replay = || {
            let mut history = vec![serde_json::json!({"role":"tool","content":big_output}); 3];
            history.push(serde_json::json!({"role":"assistant","content":"received"}));
            replay_saved_microcompact(&session, None, &mut history).unwrap();
            assert_eq!(history[0]["content"], history[1]["content"]);
            assert_eq!(history[2]["content"], big_output);
            history[0]["content"].as_str().unwrap().to_owned()
        };
        let marker = replay();
        let (_, path) = marker.rsplit_once("\noutput_file: ").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), big_output);
        assert_eq!(marker, replay());
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        let expected_drop = (big_output.len() - marker.len()) * 2;
        assert_eq!(bytes_before - bytes_after, expected_drop);
    }
}
