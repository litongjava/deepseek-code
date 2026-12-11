use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::Path;
use std::sync::{Condvar, Mutex};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct InvalidFormat(pub(super) String);

pub(super) const GLOBAL: i32 = 0x4443_4c47; // DCLG
pub(super) const SESSION: i32 = 0x4443_4c53; // DCLS
pub(super) const GLOBAL_VERSION: i32 = 22;
pub(super) const SESSION_VERSION: i32 = 17;

pub(super) fn canonical_uuid(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

pub(super) fn storage_key(id: &str) -> Result<String> {
    ensure!(
        !id.is_empty() && id.len() <= 256,
        "Expected 1..256 bytes in session ID"
    );
    Ok(if canonical_uuid(id) {
        id.to_owned()
    } else {
        format!("sha256-{:x}", Sha256::digest(id.as_bytes()))
    })
}

pub(super) fn is_storage_key(key: &str) -> bool {
    canonical_uuid(key)
        || key.strip_prefix("sha256-").is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        })
}

thread_local! { static STORE_CALLBACK: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) }; }

pub(super) fn allow_entry() -> Result<()> {
    super::panel_access::checkpoint()?;
    if let Some(held) = STORE_CALLBACK.get() {
        anyhow::bail!("Cannot enter a store operation from a {held}");
    }
    Ok(())
}

pub(super) fn callback<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    with_checkout("session transaction callback", body)
}

pub(super) fn with_checkout<T>(held: &'static str, body: impl FnOnce() -> Result<T>) -> Result<T> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            STORE_CALLBACK.set(None);
        }
    }
    allow_entry()?;
    STORE_CALLBACK.set(Some(held));
    let _reset = Reset;
    body()
}

// Cleanup and multi-key admission must also cover locks taken indirectly by
// namespace checks, edit recovery and shard upgrades on the same call stack.
thread_local! {
    static TRY_LIFECYCLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn without_lifecycle_wait<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            TRY_LIFECYCLE.set(self.0);
        }
    }
    let _restore = Restore(TRY_LIFECYCLE.replace(true));
    body()
}

#[derive(Debug, thiserror::Error)]
#[error("Session lifecycle lock is busy: {0}")]
pub(super) struct LifecycleBusy(std::path::PathBuf);

pub(super) fn lifecycle_wait_allowed() -> bool {
    !TRY_LIFECYCLE.get()
}

pub(super) fn lock_existing(path: &Path, exclusive: bool) -> Result<File> {
    allow_entry()?;
    let file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("Opening lifecycle lock {}", path.display()))?;
    if !lifecycle_wait_allowed() {
        let result = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        return match result {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => Err(LifecycleBusy(path.into()).into()),
            Err(fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("Locking {}", path.display()))
            }
        };
    }
    if exclusive {
        file.lock()
    } else {
        file.lock_shared()
    }
    .with_context(|| format!("Acquiring lifecycle lock {}", path.display()))?;
    Ok(file)
}

pub(super) fn lock_keys(dir: &Path, mut keys: Vec<&str>, exclusive: bool) -> Result<Vec<File>> {
    keys.sort_unstable();
    keys.dedup();
    keys.into_iter()
        .map(|key| lock_existing(&dir.join(key), exclusive))
        .collect()
}

pub(super) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    // Windows publishes namespace changes with a write-through move below.
    #[cfg(windows)]
    let _ = dir;
    Ok(())
}

pub(super) fn durable_move(from: &Path, to: &Path) -> Result<()> {
    rename(from, to)?;
    sync_dir(to.parent().unwrap())?;
    sync_dir(from.parent().unwrap())
}

pub(super) fn rename(from: &Path, to: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(old: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let wide = |p: &Path| {
            p.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let (source, dest) = (wide(from), wide(to));
        // Same-volume, no replace, MOVEFILE_WRITE_THROUGH.
        if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), 8) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(unix)]
    fs::rename(from, to)?;
    Ok(())
}

pub(super) fn open(path: &Path, flags: OpenFlags) -> Result<Connection> {
    open_timed(path, flags, 5000)
}
pub(super) fn open_timed(path: &Path, flags: OpenFlags, timeout_ms: u64) -> Result<Connection> {
    ensure!(
        fs::symlink_metadata(path)
            .with_context(|| format!("inspecting {}", path.display()))?
            .is_file(),
        "{} is not a regular file",
        path.display()
    );
    let conn = Connection::open_with_flags(
        path,
        flags | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .with_context(|| format!("opening {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_millis(timeout_ms))?;
    super::panel_access::bound_connection(&conn)?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL")?;
    Ok(conn)
}

pub(super) fn file_identity(path: &Path) -> Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file(), "Expected regular database file");
        Ok((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        crate::fs::windows_file_id(&File::open(path)?)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Session schema version {0} requires an upgrade")]
pub(super) struct SessionNeedsUpgrade(i32);

/// Bounded checks for an admitted incarnation. Schema edits invalidate the
/// cached format check. Unsealed external history edits require revalidation.
pub(super) fn session_header(c: &Connection) -> Result<(i64, Option<[u8; 16]>)> {
    let (app,version,mode,schema):(i32,i32,String,i64)=c.query_row(
        "SELECT application_id,user_version,journal_mode,schema_version FROM pragma_application_id,pragma_user_version,pragma_journal_mode,pragma_schema_version", [],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    if app == SESSION && (1..SESSION_VERSION).contains(&version) {
        return Err(SessionNeedsUpgrade(version).into());
    }
    ensure!(
        app == SESSION && version == SESSION_VERSION && mode == "wal",
        "Unsupported session header"
    );
    let (seal,edit):(String,Option<[u8;16]>)=c.query_row("SELECT sealed_operation,history_edit,updated_at,created_at,message_count,content_revision,last_turn_status
        FROM deepseek_code_manifest JOIN deepseek_code_projection_state USING(singleton) WHERE singleton=1", [], |r|{
        r.get::<_,String>(2)?; r.get::<_,String>(3)?; r.get::<_,i64>(4)?; r.get::<_,i64>(5)?; r.get::<_,Option<String>>(6)?;
        Ok((r.get(0)?,r.get(1)?))
    })?;
    ensure!(canonical_uuid(&seal), "Invalid session seal");
    Ok((schema, edit))
}

pub(super) fn verify(conn: &Connection, kind: i32) -> Result<()> {
    verify_version(conn, kind, schema_version(kind))
}

pub(super) fn verify_supported_session(c: &Connection) -> Result<()> {
    let version: i32 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        (1..=SESSION_VERSION).contains(&version),
        "Unsupported session schema version"
    );
    verify_version(c, SESSION, version)
}

fn additions(kind: i32) -> &'static str {
    if kind == GLOBAL {
        include_str!("delivery.sql")
    } else {
        include_str!("history.sql")
    }
}

pub(super) fn needs_upgrade(path: &Path, kind: i32) -> Result<bool> {
    let c = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(c.query_row("SELECT application_id=?1 AND user_version BETWEEN 1 AND ?2-1 FROM pragma_application_id,pragma_user_version", [kind, schema_version(kind)], |r| r.get(0))?)
}

// Caller owns the exclusive lifecycle lock and has checked the store identity.
pub(super) fn upgrade(path: &Path, kind: i32) -> Result<()> {
    let c = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    crate::db::write_tx(
        &c,
        "upgrade store format",
        crate::db::STARTUP_WRITE_DEADLINE,
        |tx| {
            let version: i32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
            ensure!(
                (1..schema_version(kind)).contains(&version),
                "Unsupported upgrade"
            );
            verify_version(&tx, kind, version)?;
            if version == 1 {
                tx.execute_batch(additions(kind))?;
            }
            if kind == GLOBAL && version < 3 {
                tx.execute_batch(include_str!("inbox_v3.sql"))?;
            }
            if (kind == GLOBAL && version < 4) || (kind == SESSION && version < 3) {
                install_state(&tx, kind)?;
            }
            if kind == SESSION && version < 16 {
                if version < 4 {
                    install_session_v4(&tx)?;
                }
                if version < 5 {
                    tx.execute_batch(include_str!("session_v5.sql"))?;
                }
                if version < 6 {
                    tx.execute_batch(include_str!("session_v6.sql"))?;
                }
                tx.execute_batch(include_str!("session_v7.sql"))?;
                tx.execute_batch(include_str!("session_v9.sql"))?;
                super::admission::install(path)?;
                if version < 10 {
                    tx.execute_batch(include_str!("session_v10.sql"))?;
                    tx.execute("UPDATE projection_state SET prompts_dirty=1", [])?;
                    tx.execute(
                        "UPDATE manifest SET content_revision=content_revision+1",
                        [],
                    )?;
                }
                if version < 11 {
                    tx.execute_batch(include_str!("session_v11.sql"))?;
                }
                if version < 12 {
                    tx.execute_batch(include_str!("session_v12.sql"))?;
                    // V11 sync could reorder equal prompts. Its digest identifies
                    // content only, so a retry must append after an upgrade.
                    tx.execute(
                        "DELETE FROM peripheral_settings WHERE key GLOB 'first-chat-receipt.*'",
                        [],
                    )?;
                }
                if version < 15 {
                    crate::db::context_search_index::migrate(tx)?;
                }
            }
            if kind == SESSION && version < 17 {
                migrate_session_to_v17(tx)?;
                if version < 10 {
                    super::history::flush_summary(tx)?;
                }
            }
            if kind == GLOBAL && version < 17 {
                if version < 5 {
                    install_global_v5(tx)?;
                }
                tx.execute_batch(include_str!("global_v6.sql"))?;
                tx.execute_batch(include_str!("global_v7.sql"))?;
                tx.execute_batch(include_str!("global_v8.sql"))?;
                tx.execute_batch(include_str!("global_v9.sql"))?;
                if version < 10 {
                    tx.execute_batch(include_str!("global_v10.sql"))?;
                }
                if version < 11 {
                    tx.execute_batch(include_str!("global_v11.sql"))?;
                }
                tx.execute_batch(include_str!("global_v12.sql"))?;
                tx.execute_batch(include_str!("global_v13.sql"))?;
                tx.execute_batch(include_str!("global_v14.sql"))?;
                tx.execute_batch(include_str!("global_v16.sql"))?;
                if !tx.prepare(
                    "SELECT 1 FROM pragma_table_info('session_input_queue') WHERE name='prompt_origin'"
                )?.exists([])? {
                    tx.execute_batch(include_str!("global_v17.sql"))?;
                }
                if version < 15 {
                    tx.execute_batch(include_str!("global_v15.sql"))?;
                }
            }
            if kind == GLOBAL && version < 18 {
                migrate_global_to_v18(tx)?;
            }
            if kind == GLOBAL && version < 21 {
                migrate_global_to_v21(tx)?;
            }
            if kind == GLOBAL && version < 22 {
                tx.execute_batch(include_str!("global_v22.sql"))?;
            }
            tx.pragma_update(None, "user_version", schema_version(kind))?;
            // Roll back an upgrade that cannot produce the current store layout.
            if kind == GLOBAL {
                verify_version(tx, kind, GLOBAL_VERSION)?;
            }
            Ok(())
        },
    )
}

fn rename_unprefixed_tables(tx: &Connection, skip: &[&str]) -> Result<()> {
    let tables: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT name FROM sqlite_schema
             WHERE type='table'
               AND name NOT LIKE 'sqlite_%'
               AND name NOT LIKE 'deepseek_code_%'
             ORDER BY name",
        )?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for table in tables {
        if skip.contains(&table.as_str()) {
            continue;
        }
        tx.execute_batch(&format!(
            "ALTER TABLE \"{table}\" RENAME TO \"deepseek_code_{table}\""
        ))?;
    }
    Ok(())
}

fn migrate_global_to_v18(tx: &Connection) -> Result<()> {
    rename_unprefixed_tables(tx, &[])
}

fn migrate_global_to_v21(tx: &Connection) -> Result<()> {
    let has_col = |name: &str| -> Result<bool> {
        Ok(tx
            .prepare(
                "SELECT 1 FROM pragma_table_info('deepseek_code_session_inbox') WHERE name=?1",
            )?
            .exists([name])?)
    };
    if !has_col("notice_sender")? {
        tx.execute_batch("ALTER TABLE deepseek_code_session_inbox ADD COLUMN notice_sender TEXT;")?;
    }
    if !has_col("notice_state")? {
        tx.execute_batch("ALTER TABLE deepseek_code_session_inbox ADD COLUMN notice_state TEXT;")?;
    }
    if !has_col("notice_title")? {
        tx.execute_batch(
            "ALTER TABLE deepseek_code_session_inbox ADD COLUMN notice_title TEXT;
             UPDATE deepseek_code_session_inbox AS i SET notice_title=coalesce((
                 SELECT c.title FROM deepseek_code_conversations c
                 WHERE c.id=i.sender AND c.incarnation=i.sender_incarnation
             ), 'Agent') WHERE notified=1;",
        )?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS deepseek_code_transcript_recipients (
            message_id TEXT NOT NULL,
            sender TEXT NOT NULL REFERENCES deepseek_code_conversations(id) ON DELETE CASCADE,
            label TEXT NOT NULL,
            PRIMARY KEY (sender, message_id)
        );",
    )?;
    Ok(())
}

fn migrate_session_to_v17(tx: &Connection) -> Result<()> {
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS transcript_trajectory_insert;
         DROP TRIGGER IF EXISTS transcript_trajectory_delete;
         DROP TRIGGER IF EXISTS transcript_trajectory_update;",
    )?;
    rename_unprefixed_tables(tx, &["message_trajectory"])?;
    let has_mr_col = |name: &str| -> Result<bool> {
        Ok(tx
            .prepare("SELECT 1 FROM pragma_table_info('deepseek_code_model_requests') WHERE name=?1")?
            .exists([name])?)
    };
    if !has_mr_col("normalized_usage")? {
        tx.execute_batch(
            "ALTER TABLE deepseek_code_model_requests ADD COLUMN normalized_usage TEXT;",
        )?;
    }
    if !has_mr_col("origin_session")? {
        tx.execute_batch(
            "ALTER TABLE deepseek_code_model_requests ADD COLUMN origin_session TEXT;",
        )?;
    }
    let has_rmd_norm: bool = tx
        .prepare(
            "SELECT 1 FROM pragma_table_info('deepseek_code_request_metric_deltas') WHERE name='normalized_usage'",
        )?
        .exists([])?;
    if !has_rmd_norm {
        tx.execute_batch(
            "ALTER TABLE deepseek_code_request_metric_deltas ADD COLUMN normalized_usage TEXT;",
        )?;
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS deepseek_code_message_trajectory_requests (
            message_id TEXT NOT NULL REFERENCES deepseek_code_messages(id) ON DELETE CASCADE,
            seq INTEGER NOT NULL,
            request_id TEXT,
            request_number INTEGER,
            source TEXT,
            provider_id TEXT,
            system_prompt_ref TEXT,
            tools_ref TEXT,
            system_messages_ref TEXT,
            provider_reasoning_json TEXT,
            has_response_blocks INTEGER NOT NULL DEFAULT 0,
            response_blocks_json TEXT,
            extra_json TEXT NOT NULL,
            PRIMARY KEY (message_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_deepseek_code_message_trajectory_requests_request_id
            ON deepseek_code_message_trajectory_requests(request_id);
        CREATE TRIGGER transcript_trajectory_insert AFTER INSERT ON deepseek_code_message_trajectory_requests BEGIN
            UPDATE deepseek_code_projection_state
            SET transcript_bytes = transcript_bytes
                + length(CAST(NEW.extra_json AS BLOB))
                + coalesce(length(CAST(NEW.provider_reasoning_json AS BLOB)), 0)
                + coalesce(length(CAST(NEW.response_blocks_json AS BLOB)), 0);
        END;
        CREATE TRIGGER transcript_trajectory_delete AFTER DELETE ON deepseek_code_message_trajectory_requests BEGIN
            UPDATE deepseek_code_projection_state
            SET transcript_bytes = transcript_bytes
                - length(CAST(OLD.extra_json AS BLOB))
                - coalesce(length(CAST(OLD.provider_reasoning_json AS BLOB)), 0)
                - coalesce(length(CAST(OLD.response_blocks_json AS BLOB)), 0);
        END;
        CREATE TRIGGER transcript_trajectory_update AFTER UPDATE OF extra_json, provider_reasoning_json, response_blocks_json ON deepseek_code_message_trajectory_requests
        WHEN NEW.extra_json IS NOT OLD.extra_json
          OR NEW.provider_reasoning_json IS NOT OLD.provider_reasoning_json
          OR NEW.response_blocks_json IS NOT OLD.response_blocks_json BEGIN
            UPDATE deepseek_code_projection_state
            SET transcript_bytes = transcript_bytes
                + (length(CAST(NEW.extra_json AS BLOB))
                   + coalesce(length(CAST(NEW.provider_reasoning_json AS BLOB)), 0)
                   + coalesce(length(CAST(NEW.response_blocks_json AS BLOB)), 0))
                - (length(CAST(OLD.extra_json AS BLOB))
                   + coalesce(length(CAST(OLD.provider_reasoning_json AS BLOB)), 0)
                   + coalesce(length(CAST(OLD.response_blocks_json AS BLOB)), 0));
        END;",
    )?;
    let has_legacy_trajectory: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='message_trajectory')",
        [],
        |r| r.get(0),
    )?;
    if has_legacy_trajectory {
        let legacy_rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT message_id, requests_json FROM message_trajectory")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        for (message_id, raw_json) in legacy_rows {
            match serde_json::from_str::<serde_json::Value>(&raw_json) {
                Ok(serde_json::Value::Array(items)) => {
                    for (seq, item) in items.iter().enumerate() {
                        crate::db::message_repo::save_trajectory_item(
                            tx,
                            &message_id,
                            seq as i64,
                            item,
                        )?;
                    }
                }
                Ok(serde_json::Value::Null) => {}
                Ok(other) => {
                    crate::db::message_repo::save_trajectory_item(tx, &message_id, 0, &other)?;
                }
                Err(_) => {
                    // Preserve unparseable legacy payload in extra_json so corrupt-row checks remain faithful.
                    tx.execute(
                        "INSERT INTO deepseek_code_message_trajectory_requests(message_id, seq, has_response_blocks, extra_json)
                         VALUES (?1, 0, 0, ?2)",
                        rusqlite::params![message_id, raw_json],
                    )?;
                }
            }
        }
        tx.execute_batch("DROP TABLE message_trajectory;")?;
    }
    tx.execute_batch(
        "UPDATE deepseek_code_projection_state SET transcript_bytes =
            (SELECT coalesce(sum(length(CAST(content AS BLOB)) + coalesce(length(CAST(thinking AS BLOB)), 0)), 0) FROM deepseek_code_messages)
          + (SELECT coalesce(sum(coalesce(length(CAST(input AS BLOB)), 0) + coalesce(length(CAST(output AS BLOB)), 0)), 0) FROM deepseek_code_tool_calls)
          + (SELECT coalesce(sum(length(CAST(extra_json AS BLOB)) + coalesce(length(CAST(provider_reasoning_json AS BLOB)), 0) + coalesce(length(CAST(response_blocks_json AS BLOB)), 0)), 0) FROM deepseek_code_message_trajectory_requests);",
    )?;
    Ok(())
}

fn install_session_v4(c: &Connection) -> Result<()> {
    c.execute_batch(include_str!("projection.sql"))?;
    // A legacy timestamp cannot attest to bytes read before the upgrade.
    c.execute_batch("ALTER TABLE file_read_stamps ADD COLUMN digest BLOB")?;
    c.execute_batch(include_str!("compaction_target.sql"))?;
    Ok(())
}

fn install_global_v5(c: &Connection) -> Result<()> {
    c.execute_batch(include_str!("shared_domains.sql"))?;
    c.execute_batch(include_str!("global_v5.sql"))?;
    Ok(())
}

fn install_state(c: &Connection, kind: i32) -> Result<()> {
    if kind == GLOBAL {
        c.execute_batch(include_str!("summaries.sql"))?;
    } else {
        c.execute_batch(include_str!("state.sql"))?;
        crate::db::context_search_index::migrate(c)?;
    }
    Ok(())
}

fn verify_version(conn: &Connection, kind: i32, expected: i32) -> Result<()> {
    verify_structure(conn, kind, expected)?;
    if kind == SESSION {
        verify_history(conn, expected)?;
    }
    Ok(())
}

pub(super) fn verify_structure(conn: &Connection, kind: i32, expected: i32) -> Result<()> {
    verify_tables(conn, kind, expected, "wal")
}

// The exporter's source reader has checked the WAL header before making an
// anonymous cold snapshot. SQLite uses a rollback journal for that private DB.
pub(super) fn verify_export(conn: &Connection, kind: i32) -> Result<()> {
    if conn.path() != Some("") {
        return verify(conn, kind);
    }
    verify_tables(conn, kind, schema_version(kind), "delete")?;
    if kind == SESSION {
        verify_history(conn, schema_version(kind))?;
    }
    Ok(())
}

fn is_prefixed_version(kind: i32, version: i32) -> bool {
    (kind == GLOBAL && version >= 18) || (kind == SESSION && version >= 17)
}

pub(super) fn table_name(kind: i32, version: i32, base: &str) -> String {
    if is_prefixed_version(kind, version) {
        format!("deepseek_code_{base}")
    } else {
        base.to_owned()
    }
}

fn verify_tables(conn: &Connection, kind: i32, expected: i32, journal_mode: &str) -> Result<()> {
    let (app, version, journal): (i32, i32, String) = conn.query_row(
        "SELECT application_id,user_version,journal_mode FROM pragma_application_id,pragma_user_version,pragma_journal_mode",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if app != kind {
        return Err(InvalidFormat(format!("Unexpected SQLite application ID {app}")).into());
    }
    if version != expected {
        return Err(InvalidFormat(format!("Unsupported schema version {version}")).into());
    }
    if journal != journal_mode {
        return Err(InvalidFormat(format!("Expected {journal_mode} journal mode")).into());
    }
    let tbl = |name: &str| table_name(kind, expected, name);
    let tables: &[(&str, &str)] = if kind == GLOBAL {
        &[
            ("store_identity", "singleton store_uuid"),
            ("projects", "id name description instructions workspace_path is_archived created_at updated_at"),
            ("project_folders", "project_id path trusted sort_order"),
            ("conversations", "id storage_key incarnation title model provider workspace_path project_id workspace_mode research_mode pinned archived metadata_revision created_at updated_at message_count content_revision last_turn_status first_prompt latest_prompt git_branch transcript_bytes"),
            ("lifecycle", "operation store_uuid id storage_key incarnation kind metadata quarantine_reason"),
        ]
    } else {
        &[
            ("manifest", "singleton store_uuid id incarnation sealed_operation created_at updated_at message_count content_revision last_turn_status"),
            ("messages", "id conversation_id role content thinking created_at is_compact_boundary sort_order"),
            ("message_user_content", "message_id content_json"),
        ]
    };
    let added: &[(&str, &str)] = if expected == 1 {
        &[]
    } else if kind == GLOBAL {
        &[
            ("conversation_private_workspace_bindings", "child_id parent_id parent_incarnation"),
            ("conversation_worktree_backends", "conversation_id backend metadata"),
            ("conversation_worktrees", "conversation_id project_id source_path repo_path path branch"),
            ("legacy_session_imports", "id digest project_id incarnation"),
            ("import_members", "storage_key batch operation digest abort_reason"),
            ("session_inbox", "id sender recipient project_source payload size created_at state generation read blocked_reason committed_at"),
            ("session_inbox_consumers", "session_id generation"),
            ("session_inbox_operations", "sender operation_id message_id"),
            ("session_input_queue", "id session_id request_id admission_digest payload mode revision state delivery_id target"),
            ("session_input_queue_control", "session_id paused"),
        ]
    } else {
        &[
            ("attachments", "id message_id file_name file_type mime_type file_size source"),
            ("code_diffs", "id conversation_id message_id file_path original_content modified_content diff_text status applied_at created_at"),
            ("delivery_generations", "delivery_id turn_id"),
            ("child_invocations", "attempt_key parent_message child_incarnation invocation"),
            ("delivery_receipts", "delivery_id digest effect_id kind"),
            ("execution_turns", "id conversation_id source_turn_id started_at ended_at elapsed_ms status"),
            ("mcp_tool_outputs", "conversation_id tool_use_id content_json metadata_json display_text is_error"),
            ("message_turns", "message_id turn_id"),
            ("model_requests", "id message_id conversation_id request_number provider_id model response_model api_format status started_at_ms first_token_at_ms ended_at_ms total_duration_ms ttft_ms generation_ms throughput_tokens_per_second input_tokens output_tokens reasoning_tokens content_tokens total_tokens cache_read_tokens cache_write_tokens max_output_tokens effort finish_reason response_id timing_source error response_blocks_json usage_json"),
            ("native_boundaries", "message_id value"),
            ("compaction_state", "singleton local_count"),
            ("permission_approvals", "id conversation_id message_id tool_name action risk_level status user_decision decision_reason created_at decided_at"),
            ("request_blobs", "hash body"),
            ("session_agents", "conversation_id definition"),
            ("session_permission_authority", "id conversation_id source origin_id content_json"),
            ("tool_call_notes", "tool_call_id note"),
            ("tool_call_origins", "tool_call_id parent_tool_call_id sequence origin"),
            ("tool_call_timings", "tool_call_id duration_ms"),
            ("tool_calls", "id message_id name input output is_error sort_order"),
            ("tool_queued_inputs", "tool_call_id inputs_json"),
        ]
    };
    let trajectory: &[(&str, &str)] = if kind == SESSION && expected >= 17 {
        &[(
            "message_trajectory_requests",
            "message_id seq request_id request_number source provider_id system_prompt_ref tools_ref system_messages_ref provider_reasoning_json has_response_blocks response_blocks_json extra_json",
        )]
    } else if kind == SESSION && expected > 1 {
        &[("message_trajectory", "message_id requests_json")]
    } else {
        &[]
    };
    if kind == GLOBAL && expected >= 17 {
        conn.prepare(&format!("SELECT prompt_origin FROM {} LIMIT 0", tbl("session_input_queue")))?;
    }
    if kind == GLOBAL && expected >= 3 {
        conn.prepare(&format!("SELECT sender_incarnation FROM {} LIMIT 0", tbl("session_inbox")))?;
    }
    let state: &[(&str, &str)] = if kind == GLOBAL && expected >= 4 {
        &[
            ("global_settings", "domain name value"),
            (
                "conversations",
                "request_count input_tokens output_tokens total_tokens",
            ),
        ]
    } else if kind == SESSION && expected >= 3 {
        let t_sources = tbl("context_search_sources");
        let t_messages = tbl("messages");
        let t_tool_calls = tbl("tool_calls");
        let search_objects: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE
             (type='index' AND tbl_name=?1
              AND name IN ('context_search_order','context_search_boundary_order')) OR
             (type='trigger' AND (
                (tbl_name=?2 AND name IN ('context_search_messages_insert','context_search_messages_update','context_search_messages_delete')) OR
                (tbl_name=?3 AND name IN ('context_search_tool_calls_insert','context_search_tool_calls_update','context_search_tool_calls_delete'))
             ))",
            [&t_sources, &t_messages, &t_tool_calls],
            |r| r.get(0),
        )?;
        ensure!(
            search_objects == 8,
            "Missing required session search index or trigger"
        );
        &[
            ("peripheral_settings", "key value"),
            ("file_read_stamps", "path modified_ns size"),
            ("compaction_request", "singleton id keep"),
            ("compaction_checkpoint", "fingerprint request_key summary"),
            ("approved_plan_boundaries", "message_id"),
            ("message_metadata", "message_id value"),
            ("request_metadata", "request_id value"),
            (
                "context_search_sources",
                "kind id owner sort_order sequence label stamp boundary size chunked",
            ),
            ("context_search_chunks", "kind id part body"),
        ]
    } else {
        &[]
    };
    let v4: &[(&str, &str)] = if kind == SESSION && expected >= 4 {
        let t_messages = tbl("messages");
        let t_requests = tbl("model_requests");
        let t_typed = tbl("message_user_content");
        let objects: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE
             (type='index' AND tbl_name=?1 AND name='projection_prompt_order') OR
             (type='trigger' AND (
                (tbl_name=?1 AND name IN ('projection_message_insert','projection_message_update','projection_message_delete','cancel_rewound_compaction'))
                OR (tbl_name=?2 AND name IN ('projection_request_insert','projection_request_update','projection_request_delete'))
                OR (tbl_name=?3 AND name IN ('projection_typed_insert','projection_typed_update','projection_typed_delete'))))",
            [&t_messages, &t_requests, &t_typed],
            |r| r.get(0),
        )?;
        ensure!(
            objects == 11,
            "Missing required session summary index or trigger"
        );
        &[("projection_state","singleton transcript_bytes first_prompt latest_prompt prompts_dirty history_edit request_count input_tokens output_tokens total_tokens"),
          ("compaction_request","target_message"), ("compaction_cancellations","id reason"), ("file_read_stamps","digest"), ("request_metric_deltas","direction")]
    } else {
        &[]
    };
    let mut columns = conn.prepare_cached(
        "SELECT p.name FROM main.sqlite_schema AS t, pragma_table_info(t.name,'main') AS p
         WHERE t.type='table' AND t.name=?1",
    )?;
    if kind == SESSION && expected >= 5 {
        let t_turns = tbl("execution_turns");
        let t_messages = tbl("messages");
        let t_tool_calls = tbl("tool_calls");
        let required: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema WHERE
            (type='index' AND tbl_name=?1 AND name='idx_execution_turns_conversation') OR
            (type='trigger' AND tbl_name=?2 AND name IN ('transcript_thinking_insert','transcript_thinking_delete','transcript_thinking_update')) OR
            (type='trigger' AND tbl_name=?3 AND name IN ('transcript_tool_insert','transcript_tool_delete','transcript_tool_update'))",
            [&t_turns, &t_messages, &t_tool_calls], |r|r.get(0))?;
        ensure!(
            required == 7,
            "Missing session turn index or transcript size trigger"
        );
    }
    if kind == SESSION && expected >= 6 {
        let t_traj = if expected >= 17 {
            tbl("message_trajectory_requests")
        } else {
            tbl("message_trajectory")
        };
        let triggers: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema WHERE type='trigger'
            AND tbl_name=?1 AND name IN ('transcript_trajectory_insert','transcript_trajectory_delete','transcript_trajectory_update')", [&t_traj], |r|r.get(0))?;
        ensure!(triggers == 3, "Missing trajectory size trigger");
    }
    let shared = if kind == GLOBAL && expected >= 5 {
        let t_conversations = tbl("conversations");
        let indexes: i64 = conn.query_row("SELECT count(*) FROM sqlite_schema WHERE tbl_name=?1 AND
            ((type='index' AND name IN ('directory_order','directory_project_order','directory_activity')) OR
            (type='trigger' AND name='conversation_binding_changed'))", [&t_conversations], |r|r.get(0))?;
        ensure!(
            indexes == 4,
            "Missing global directory index or binding trigger"
        );
        super::global_format::TABLES
    } else {
        &[]
    };
    let bindings: &[(&str, &str)] = if kind == GLOBAL && expected >= 6 {
        &[
            (
                "cli_binding_generations",
                "session_id generation pending legacy_pid target_provider target_model",
            ),
            (
                "cli_binding_failures",
                "session_id generation requested restored",
            ),
            (
                "cli_binding_reservations",
                "session_id generation requester effort requested restored",
            ),
            (
                "cli_binding_revisions",
                "session_id generation previous digest options",
            ),
            ("cli_binding_efforts", "session_id revision effort"),
        ]
    } else {
        &[]
    };
    let sync: &[(&str, &str)] = if expected < 7 {
        &[]
    } else if kind == GLOBAL {
        &[("sync_publications", "id digest incarnation")]
    } else {
        &[("sync_receipts", "digest content_revision metadata_revision")]
    };
    let evidence: &[(&str, &str)] = if kind == GLOBAL && expected >= 8 {
        &[
            (
                "sa_completion_evidence",
                "event_id session_id incarnation content_revision",
            ),
            ("sa_member_sessions", "task_id role session_id incarnation"),
        ]
    } else {
        &[]
    };
    let parents: &[(&str, &str)] = if kind == GLOBAL && expected >= 9 {
        &[(
            "session_execution_parents",
            "child_id parent_id parent_incarnation",
        )]
    } else {
        &[]
    };
    let tester: &[(&str, &str)] = if kind == GLOBAL && expected >= 22 {
        &[("sa_tasks", "tester_session_id tester_agent_status")]
    } else {
        &[]
    };
    let inbox: &[(&str, &str)] = if kind == GLOBAL && expected >= 21 {
        &[
            (
                "session_inbox",
                "recipient_source notified notice_sender notice_state notice_title",
            ),
            ("transcript_recipients", "sender message_id label"),
        ]
    } else if kind == GLOBAL && expected >= 11 {
        &[("session_inbox", "recipient_source notified")]
    } else {
        &[]
    };
    let worker_records: &[(&str, &str)] = if kind == GLOBAL && expected >= 12 {
        &[("child_owners", "child_incarnation parent_incarnation record"),
          ("parked_sessions", "parent_incarnation child_incarnation initial_worker_id created_at")]
    } else {
        &[]
    };
    let registrations: &[(&str, &str)] = if kind == GLOBAL && expected >= 13 {
        &[
            (
                "background_agents",
                "job parent_incarnation child_incarnation agent_type description started_at",
            ),
            ("sa_coder_history", "task_id session_id incarnation"),
        ]
    } else {
        &[]
    };
    if kind == GLOBAL && expected >= 16 {
        conn.prepare(&format!(
            "SELECT incarnation,path_key,revision FROM {} LIMIT 0",
            tbl("execution_workspace_paths")
        ))?;
    }
    let edits: &[(&str, &str)] = if kind == GLOBAL && expected >= 14 {
        &[("conversation_edit_decisions", "incarnation operation")]
    } else {
        &[]
    };
    let removed: &[(&str, &str)] = if kind == SESSION && expected >= 9 {
        &[("removed_message_owners", "id role")]
    } else {
        &[]
    };
    let receipts: &[(&str, &str)] = if kind == SESSION && expected >= 12 {
        &[("first_chat_receipts", "message_id digest")]
    } else {
        &[]
    };
    if kind == SESSION && expected >= 13 {
        conn.prepare(&format!(
            "SELECT model_output,model_preview,model_recovery,model_search FROM {} LIMIT 0",
            tbl("tool_calls")
        ))?;
        conn.prepare(&format!(
            "SELECT model_content,model_recovery FROM {} LIMIT 0",
            tbl("messages")
        ))?;
        conn.prepare(&format!(
            "SELECT model_content_json FROM {} LIMIT 0",
            tbl("mcp_tool_outputs")
        ))?;
    }
    if kind == SESSION && expected >= 14 {
        conn.prepare(&format!("SELECT model_checked FROM {} LIMIT 0", tbl("tool_calls")))?;
    }
    if kind == SESSION && expected >= 15 {
        conn.prepare(&format!(
            "SELECT request_id,provider_call_id FROM {} LIMIT 0",
            tbl("tool_calls")
        ))?;
    }
    let accounting: &[(&str, &str)] = if kind == SESSION && expected >= 17 {
        &[
            ("model_requests", "normalized_usage origin_session"),
            ("request_metric_deltas", "normalized_usage"),
        ]
    } else {
        &[]
    };
    for &(table, required) in tables
        .iter()
        .chain(added)
        .chain(trajectory)
        .chain(state)
        .chain(v4)
        .chain(shared)
        .chain(bindings)
        .chain(sync)
        .chain(evidence)
        .chain(parents)
        .chain(inbox)
        .chain(tester)
        .chain(worker_records)
        .chain(registrations)
        .chain(edits)
        .chain(removed)
        .chain(receipts)
        .chain(accounting)
    {
        let resolved = tbl(table);
        let actual = columns
            .query_map([&resolved], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for name in required.split_ascii_whitespace() {
            if !actual.iter().any(|col| col == name) {
                return Err(
                    InvalidFormat(format!("Missing required column {resolved}.{name}")).into(),
                );
            }
        }
    }
    Ok(())
}

fn verify_history(conn: &Connection, expected: i32) -> Result<()> {
    let t_manifest = table_name(SESSION, expected, "manifest");
    let t_messages = table_name(SESSION, expected, "messages");
    let t_typed = table_name(SESSION, expected, "message_user_content");
    let (seal, count): (String, i64) = conn.query_row(
            &format!("SELECT singleton,store_uuid,id,incarnation,sealed_operation,created_at,updated_at,
                    message_count,content_revision,last_turn_status FROM {t_manifest} WHERE singleton=1"),
            [],
            |row| {
                for field in ["store_uuid", "id", "incarnation", "created_at", "updated_at"] {
                    row.get::<_, String>(field)?;
                }
                row.get::<_, i64>("singleton")?;
                row.get::<_, i64>("content_revision")?;
                row.get::<_, Option<String>>("last_turn_status")?;
                Ok((row.get("sealed_operation")?, row.get("message_count")?))
            },
        )?;
    if !canonical_uuid(&seal) {
        return Err(InvalidFormat("Invalid session seal".into()).into());
    }
    let first: Option<String> = if expected >= 17 {
        super::SessionRead(conn)
            .initial_message()
            .context("decoding initial message")?
            .map(|_| String::new())
    } else {
        conn.query_row(
            &format!("SELECT id FROM {t_messages} ORDER BY sort_order,rowid LIMIT 1"),
            [],
            |r| r.get(0),
        )
        .ok()
    };
    ensure!(
        count >= 0 && first.is_some() == (count > 0),
        "Initial message differs from manifest"
    );
    let detached: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {t_typed} t
             WHERE NOT EXISTS(SELECT 1 FROM {t_messages} m WHERE m.id=t.message_id))"),
        [],
        |row| row.get(0),
    )?;
    ensure!(!detached, "Typed content has no matching message");
    Ok(())
}

fn schema_version(kind: i32) -> i32 {
    if kind == GLOBAL {
        GLOBAL_VERSION
    } else {
        SESSION_VERSION
    }
}

pub(super) fn initialize(
    path: &Path,
    kind: i32,
    populate: impl FnOnce(&Connection) -> Result<()>,
) -> Result<Connection> {
    File::create_new(path)?;
    let mut conn = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch("PRAGMA journal_mode=WAL")?;
    if kind == SESSION {
        conn.pragma_update(None, "synchronous", "FULL")?;
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.pragma_update(None, "application_id", kind)?;
    tx.pragma_update(None, "user_version", schema_version(kind))?;
    if kind == GLOBAL {
        tx.execute_batch(include_str!("global_schema.sql"))?;
    } else {
        tx.execute_batch(include_str!("session_schema.sql"))?;
        crate::db::context_search_index::migrate(&tx)?;
    }
    populate(&tx)?;
    if kind == SESSION {
        super::admission::install(path)?;
        super::history::flush_summary(&tx)?;
    }
    tx.commit()?;
    Ok(conn)
}

pub(super) fn checkpoint(path: &Path, kind: i32) -> Result<()> {
    let conn = open(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    verify(&conn, kind)?;
    if kind == SESSION {
        conn.pragma_update(None, "synchronous", "FULL")?;
    }
    let busy: i32 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    ensure!(busy == 0, "checkpoint blocked for {}", path.display());
    conn.close().map_err(|(_, e)| e)?;
    File::options()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()?;
    sync_dir(path.parent().unwrap())
}

pub(super) fn open_root(root: &Path) -> Result<(String, bool)> {
    let layout = crate::data_layout::DataLayout::from_root(&root);
    let path = layout.global_db();
    let stage = layout.staging();
    let locks = layout.lock_path("session");
    let marker = locks.join(".initialized");
    let sessions = layout.sessions();
    if !path.try_exists()? || stage.try_exists()? {
        // This lock lives outside the removable namespace. Established v1 roots
        // do not need it unless finishing their own interrupted bootstrap.
        let bootstrap = layout.bootstrap();
        if let Some(parent) = bootstrap.parent() {
            fs::create_dir_all(parent)?;
        }
        let may_start = !path.try_exists()? && !marker.try_exists()?;
        let guard = File::options()
            .read(true)
            .write(true)
            .create(may_start)
            .truncate(false)
            .open(&bootstrap)?;
        guard.lock()?;
        if !path.try_exists()? {
            ensure!(
                !marker.try_exists()?,
                "Global directory database is missing"
            );
            if stage.try_exists()? {
                // Only files owned by an interrupted bootstrap may be discarded.
                for name in [
                    "global.db",
                    "global.db-wal",
                    "global.db-shm",
                    "global.db-journal",
                    "store-uuid",
                ] {
                    let file = stage.join(name);
                    if file.try_exists()? {
                        fs::remove_file(file)?;
                    }
                }
            } else {
                ensure!(
                    !locks.try_exists()? && !sessions.join(".staging").try_exists()?,
                    "Missing global database for existing session layout"
                );
                fs::create_dir_all(stage.parent().unwrap())?;
                fs::create_dir(&stage)?;
                sync_dir(root)?;
            }
            fs::create_dir_all(&locks)?;
            for name in [".directory", ".orphan-sweep"] {
                File::options()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(locks.join(name))?
                    .sync_all()?;
            }
            sync_dir(&locks)?;
            for name in [".staging", ".trash", ".quarantine"] {
                fs::create_dir_all(sessions.join(name))?;
            }
            sync_dir(&sessions)?;
            let staged = stage.join("global.db");
            let uuid = Uuid::new_v4().to_string();
            initialize(&staged, GLOBAL, |tx| {
                tx.execute("INSERT INTO deepseek_code_store_identity VALUES(1, ?1)", [&uuid])?;
                Ok(())
            })?;
            checkpoint(&staged, GLOBAL)?;
            let ticket = stage.join("store-uuid");
            fs::write(&ticket, &uuid)?;
            File::options().write(true).open(ticket)?.sync_all()?;
            sync_dir(&stage)?;
            sync_dir(root)?;
            rename(&staged, &path)?;
        }
        if stage.try_exists()? {
            // Replay both sides of the move, even when global.db already exists.
            sync_dir(root)?;
            sync_dir(&stage)?;
            let uuid = read_global_uuid(&path, global_version(&path)?)?;
            if !marker.try_exists()? {
                ensure!(
                    fs::read_to_string(stage.join("store-uuid"))? == uuid,
                    "Bootstrap identity changed"
                );
                let temp = locks.join(".initialized.new");
                fs::write(&temp, &uuid)?;
                File::options().write(true).open(&temp)?.sync_all()?;
                durable_move(&temp, &marker)?;
            }
            ensure!(
                fs::read_to_string(&marker)? == uuid,
                "Global store UUID changed"
            );
            sync_dir(&locks)?;
            let ticket = stage.join("store-uuid");
            if ticket.try_exists()? {
                fs::remove_file(ticket)?;
            }
            fs::remove_dir(stage)?;
            sync_dir(root)?;
        }
    }
    let mut upgraded = false;
    if global_version(&path)? < GLOBAL_VERSION {
        let _guard = lock_existing(&locks.join(".directory"), true)?;
        if global_version(&path)? < GLOBAL_VERSION {
            let ver = global_version(&path)?;
            let c = open(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let identity_table = table_name(GLOBAL, ver, "store_identity");
            let uuid: String = c.query_row(
                &format!("SELECT store_uuid FROM {identity_table} WHERE singleton=1"),
                [],
                |r| r.get(0),
            )?;
            ensure!(
                fs::read_to_string(&marker)? == uuid,
                "Global store UUID changed"
            );
            drop(c);
            upgrade(&path, GLOBAL)?;
            upgraded = true;
        }
    }
    let uuid = read_global_uuid(&path, GLOBAL_VERSION)?;
    ensure!(
        fs::read_to_string(&marker)? == uuid,
        "Global store UUID changed"
    );
    Ok((uuid, upgraded))
}

fn global_version(path: &Path) -> Result<i32> {
    let c = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: i32 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        (1..=GLOBAL_VERSION).contains(&version),
        "Unsupported global schema version"
    );
    Ok(version)
}
fn read_global_uuid(path: &Path, version: i32) -> Result<String> {
    let conn = open(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    verify_version(&conn, GLOBAL, version)?;
    integrity(&conn)?;
    let identity_table = table_name(GLOBAL, version, "store_identity");
    let store: String = conn.query_row(
        &format!("SELECT store_uuid FROM {identity_table} WHERE singleton=1"),
        [],
        |r| r.get(0),
    )?;
    ensure!(canonical_uuid(&store), "Invalid store UUID");
    Ok(store)
}

// S capacity is shared by every root in the process. Future fork writers
// can reserve both connections in one wait, before opening either snapshot.
static AVAILABLE: Mutex<usize> = Mutex::new(16);
static RELEASED: Condvar = Condvar::new();
pub(super) struct Permits(usize);
impl Permits {
    pub(super) fn try_one() -> Option<Self> {
        Self::try_with_reserve(0)
    }
    pub(super) fn try_with_reserve(reserve: usize) -> Option<Self> {
        let mut free = AVAILABLE.lock().unwrap();
        if *free <= reserve {
            return None;
        }
        *free -= 1;
        Some(Self(1))
    }
    pub(super) fn take(count: usize) -> Result<Self> {
        if super::panel_access::active() {
            let mut free = AVAILABLE.lock().unwrap();
            anyhow::ensure!(*free >= count, super::panel_access::Busy);
            *free -= count;
            return Ok(Self(count));
        }
        let mut free = RELEASED
            .wait_while(AVAILABLE.lock().unwrap(), |free| *free < count)
            .unwrap();
        *free -= count;
        Ok(Self(count))
    }
}
impl Drop for Permits {
    fn drop(&mut self) {
        *AVAILABLE.lock().unwrap() += self.0;
        RELEASED.notify_all();
    }
}
pub(super) fn integrity(conn: &Connection) -> Result<()> {
    let result: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if result != "ok" {
        return Err(InvalidFormat(format!("SQLite integrity check failed: {result}")).into());
    }
    Ok(())
}
