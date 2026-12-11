//! Analytics takes a consistent snapshot of each selected incarnation.
use super::{DirectoryFilter, SessionRead, Stores};
use anyhow::{ensure, Result};
use chrono::{Local, NaiveDate};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Default)]
pub struct CorpusUsage {
    pub days: Vec<DailyUsage>,
    pub failures: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct DailyUsage {
    pub session: String,
    pub day: NaiveDate,
    pub model: String,
    pub started_ms: i64,
    pub ended_ms: i64,
    pub requests: u64,
    pub tokens: UsageTotals,
    pub heat: i128,
}

use crate::db::request_repo::tokens;
use crate::request_usage::{RequestTokens, UsageTotals};

impl SessionRead<'_> {
    pub fn cost(&self, config: &crate::config::AppConfig) -> Result<serde_json::Value> {
        let id: String =
            self.0
                .query_row("SELECT id FROM deepseek_code_manifest WHERE singleton=1", [], |r| {
                    r.get(0)
                })?;
        crate::services::usage::cost_snapshot(self.0, &id, config)
    }
}

type Days = BTreeMap<(NaiveDate, String, String), DailyUsage>;

fn add_day(days: &mut Days, row: DailyUsage) {
    let key = (row.day, row.model.clone(), row.session.clone());
    days.entry(key)
        .and_modify(|total| {
            total.started_ms = total.started_ms.min(row.started_ms);
            total.ended_ms = total.ended_ms.max(row.ended_ms);
            total.heat += row.heat;
            total.tokens.merge(&row.tokens);
            total.requests = total.tokens.requests() as u64;
        })
        .or_insert(row);
}

#[derive(Default)]
struct ShardUsage {
    days: Days,
    // A fork can copy an in-flight request before its final counters arrive.
    compactions: Vec<(String, bool, DailyUsage)>,
}

fn usage_days(
    conn: &rusqlite::Connection,
    sharded: bool,
    cancelled: &impl Fn() -> bool,
) -> Result<ShardUsage> {
    let mut scan = ShardUsage::default();
    let (physical_id, tables) = if sharded {
        (
            "CASE WHEN json_extract(m.value,'$.kind')='compaction' THEN r.id END",
            "deepseek_code_model_requests r LEFT JOIN deepseek_code_request_metadata m ON m.request_id=r.id",
        )
    } else {
        ("NULL", "deepseek_code_model_requests")
    };
    let mut q = conn.prepare(&format!(
        "SELECT started_at_ms, coalesce(ended_at_ms,started_at_ms), coalesce(model,''), conversation_id,
                origin_session, {physical_id}, normalized_usage
         FROM {tables} WHERE started_at_ms IS NOT NULL AND (origin_session IS NULL OR {physical_id} IS NOT NULL)"))?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(!cancelled(), "Stats scan cancelled");
        let started_ms: i64 = row.get(0)?;
        let ended_ms: i64 = row.get(1)?;
        let Some(time) = chrono::DateTime::from_timestamp_millis(started_ms) else {
            continue;
        };
        let day = time.with_timezone(&Local).date_naive();
        let origin: Option<String> = row.get(4)?;
        let tokens = UsageTotals::from(tokens(row, 6)?);
        let own = origin.is_none();
        let charge = DailyUsage {
            session: origin.unwrap_or(row.get(3)?),
            day,
            model: row.get(2)?,
            started_ms,
            ended_ms,
            requests: 1,
            heat: tokens.total().unwrap_or(0).max(1),
            tokens,
        };
        if let Some(id) = row.get::<_, Option<String>>(5)? {
            scan.compactions.push((id, own, charge));
        } else {
            add_day(&mut scan.days, charge);
        }
    }
    Ok(scan)
}

impl Stores {
    pub fn usage(&self, cancelled: impl Fn() -> bool) -> Result<CorpusUsage> {
        let mut result = CorpusUsage::default();
        let mut days = Days::new();
        let mut physical = HashMap::<String, (bool, DailyUsage)>::new();
        for row in self.global().list_sessions(DirectoryFilter::default())? {
            ensure!(!cancelled(), "Stats scan cancelled");
            let id = row.conversation.id.as_str();
            let shard = self
                .open_listed(&row)
                .and_then(|s| s.read(|r| usage_days(r.0, true, &cancelled)));
            ensure!(!cancelled(), "Stats scan cancelled");
            match shard {
                Ok(scan) => {
                    for row in scan.days.into_values() {
                        add_day(&mut days, row);
                    }
                    for (id, own, charge) in scan.compactions {
                        if physical.get(&id).is_none_or(|(original, previous)| {
                            (own, charge.ended_ms) > (*original, previous.ended_ms)
                        }) {
                            physical.insert(id, (own, charge));
                        }
                    }
                }
                Err(error) => result.failures.push((id.into(), format!("{error:#}"))),
            }
        }
        for (_, charge) in physical.into_values() {
            add_day(&mut days, charge);
        }
        result.days = days.into_values().collect();
        Ok(result)
    }
}

impl crate::db::DbManager {
    pub fn usage(&self, cancelled: impl Fn() -> bool) -> Result<CorpusUsage> {
        Ok(CorpusUsage {
            days: self
                .with_conn(|c| usage_days(c, false, &cancelled))??
                .days
                .into_values()
                .collect(),
            failures: Vec::new(),
        })
    }
}

#[derive(Debug, Default)]
pub struct SkillUsage {
    pub totals: BTreeMap<String, crate::services::skill_usage::Usage>,
    pub failures: Vec<(String, String)>,
}

impl Stores {
    /// Unlike opening a session, observing statistics must not repair a pending
    /// edit, publish a projection, or upgrade an old shard on the caller's behalf.
    pub(crate) fn scan_usage_shards<T>(
        &self,
        filter: DirectoryFilter<'_>,
        cancelled: &impl Fn() -> bool,
        read: impl Fn(&super::DirectoryEntry, &SessionRead<'_>) -> Result<T>,
        mut merge: impl FnMut(T),
    ) -> Result<Vec<(String, String)>> {
        use super::{conversation_edit, layout, SessionDb};
        ensure!(!cancelled(), "Usage scan cancelled");
        let mut failures = Vec::new();
        let locks = self.layout().lock_path("session");
        for row in self.global().list_sessions(filter)? {
            ensure!(!cancelled(), "Usage scan cancelled");
            let id = &row.conversation.id;
            let key = layout::storage_key(id)?;
            let _namespace = self.namespace()?;
            let result = match layout::lock_existing(&locks.join(&key), false) {
                Err(e) => Err(e),
                Ok(_lock) => {
                    // Directory/namespace failures are global, not skipped shards.
                    let current = self.global().incarnation(id, &key)?;
                    let pending = self.pending(&key)?.is_some();
                    (|| {
                        ensure!(current.as_ref() == Some(&row.incarnation) && !pending, "Session unavailable");
                        self.check_selected(id, &row.incarnation)?;
                        ensure!(!self.sessions().join(&key).join(conversation_edit::PENDING).try_exists()?, "Session edit pending");
                        let shard = SessionDb { stores: self.clone(), id: id.clone(), key, incarnation: row.incarnation.clone() };
                        shard.connection_under_lock(rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY, |c| {
                            let tx = c.transaction()?;
                            layout::callback(|| read(&row, &SessionRead(&tx)))
                        })
                    })()
                }
            };
            ensure!(!cancelled(), "Usage scan cancelled");
            match result {
                Ok(value) => merge(value),
                Err(error) => failures.push((id.clone(), format!("{error:#}"))),
            }
        }
        ensure!(!cancelled(), "Usage scan cancelled");
        Ok(failures)
    }

    pub fn skill_usage(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        cancelled: impl Fn() -> bool,
    ) -> Result<SkillUsage> {
        let mut result = SkillUsage::default();
        let stopped = std::cell::Cell::new(false);
        let cancelled = || {
            stopped.set(stopped.get() || cancelled());
            stopped.get()
        };
        result.failures = self.scan_usage_shards(
            Default::default(), &cancelled,
            |_, r| crate::services::skill_usage::skill_snapshot(r.0, now, &cancelled),
            |shard| for (name, current) in shard {
                let total = result.totals.entry(name).or_default();
                total.uses = total.uses.saturating_add(current.uses);
                total.tokens_7d = total.tokens_7d.saturating_add(current.tokens_7d);
                total.last_used = total.last_used.max(current.last_used);
            },
        )?;
        Ok(result)
    }

    /// Like `skill_usage`, an unreadable session is skipped and reported
    /// instead of failing the whole scan.
    pub fn mcp_last_used(&self, cancelled: impl Fn() -> bool) -> Result<McpUsage> {
        let mut result = McpUsage::default();
        let stopped = std::cell::Cell::new(false);
        let cancelled = || {
            stopped.set(stopped.get() || cancelled());
            stopped.get()
        };
        result.failures = self.scan_usage_shards(
            Default::default(),
            &cancelled,
            |_, r| crate::services::skill_usage::mcp_snapshot(r.0, &cancelled),
            |shard| {
                for (name, at) in shard {
                    let last = result.latest.entry(name).or_insert(at);
                    *last = (*last).max(at);
                }
            },
        )?;
        Ok(result)
    }

    /// Scan all session shards once for both skill usage and MCP last-used
    /// timestamps, reusing a per-shard persistent cache for unchanged sessions.
    /// Like `skill_usage`, an unreadable session is skipped and reported instead
    /// of failing the whole scan.
    pub fn panel_usage(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        cancelled: impl Fn() -> bool,
    ) -> Result<PanelUsage> {
        use super::{conversation_edit, layout, SessionDb};
        use std::collections::HashSet;

        let mut result = PanelUsage::default();
        let stopped = std::cell::Cell::new(false);
        let cancelled = || {
            stopped.set(stopped.get() || cancelled());
            stopped.get()
        };
        ensure!(!cancelled(), "Usage scan cancelled");

        let cache_path = self.layout().cache_root().join(PANEL_USAGE_CACHE_FILE);
        let mut cache = load_panel_usage_cache(&cache_path);
        let mut dirty = false;
        let mut seen = HashSet::new();
        let locks = self.layout().lock_path("session");

        for row in self.global().list_sessions(DirectoryFilter::default())? {
            ensure!(!cancelled(), "Usage scan cancelled");
            let id = &row.conversation.id;
            seen.insert(id.clone());
            let key = layout::storage_key(id)?;
            let shard_dir = self.sessions().join(&key);
            let fp = shard_fingerprint(&row, &shard_dir);

            if let Some(entry) = fp.as_ref().and_then(|fp| {
                cache
                    .shards
                    .get(id)
                    .filter(|cached| &cached.fingerprint == fp)
            }) {
                let pending = self.pending(&key)?.is_some()
                    || shard_dir.join(conversation_edit::PENDING).try_exists()?;
                if !pending {
                    entry
                        .usage
                        .merge_into(now, &mut result.skills, &mut result.mcp_last_used);
                    continue;
                }
            }

            let _namespace = self.namespace()?;
            let scanned = match layout::lock_existing(&locks.join(&key), false) {
                Err(e) => Err(e),
                Ok(_lock) => {
                    let current = self.global().incarnation(id, &key)?;
                    let pending = self.pending(&key)?.is_some();
                    (|| {
                        ensure!(
                            current.as_ref() == Some(&row.incarnation) && !pending,
                            "Session unavailable"
                        );
                        self.check_selected(id, &row.incarnation)?;
                        ensure!(
                            !shard_dir.join(conversation_edit::PENDING).try_exists()?,
                            "Session edit pending"
                        );
                        let shard = SessionDb {
                            stores: self.clone(),
                            id: id.clone(),
                            key: key.clone(),
                            incarnation: row.incarnation.clone(),
                        };
                        shard.connection_under_lock(
                            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                            |c| {
                                let tx = c.transaction()?;
                                layout::callback(|| {
                                    crate::services::skill_usage::panel_snapshot_raw(&tx, &cancelled)
                                })
                            },
                        )
                    })()
                }
            };
            ensure!(!cancelled(), "Usage scan cancelled");
            match scanned {
                Ok(raw) => {
                    raw.merge_into(now, &mut result.skills, &mut result.mcp_last_used);
                    if let Some(fp) = shard_fingerprint(&row, &shard_dir) {
                        cache.shards.insert(
                            id.clone(),
                            CachedPanelShard {
                                fingerprint: fp,
                                usage: raw,
                            },
                        );
                        dirty = true;
                    }
                }
                Err(error) => {
                    if cache.shards.remove(id).is_some() {
                        dirty = true;
                    }
                    result.failures.push((id.clone(), format!("{error:#}")));
                }
            }
        }

        let before = cache.shards.len();
        cache.shards.retain(|id, _| seen.contains(id));
        if cache.shards.len() != before {
            dirty = true;
        }
        if dirty {
            save_panel_usage_cache(&cache_path, &cache);
        }
        ensure!(!cancelled(), "Usage scan cancelled");
        Ok(result)
    }
}

const PANEL_USAGE_CACHE_FILE: &str = "panel-usage-v1.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ShardFingerprint {
    incarnation: String,
    content_revision: i64,
    transcript_bytes: i64,
    updated_at: String,
    db_len: u64,
    db_mtime_ns: u128,
    wal_len: u64,
    wal_mtime_ns: u128,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedPanelShard {
    fingerprint: ShardFingerprint,
    usage: crate::services::skill_usage::RawPanelShard,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PanelUsageCache {
    version: u32,
    #[serde(default)]
    shards: HashMap<String, CachedPanelShard>,
}

fn file_stamp(path: &std::path::Path) -> Option<(u64, u128)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((meta.len(), mtime_ns))
}

fn shard_fingerprint(
    row: &super::DirectoryEntry,
    shard_dir: &std::path::Path,
) -> Option<ShardFingerprint> {
    let (db_len, db_mtime_ns) = file_stamp(&shard_dir.join("session.db"))?;
    let (wal_len, wal_mtime_ns) =
        file_stamp(&shard_dir.join("session.db-wal")).unwrap_or((0, 0));
    Some(ShardFingerprint {
        incarnation: row.incarnation.clone(),
        content_revision: row.content_revision,
        transcript_bytes: row.transcript_bytes,
        updated_at: row.conversation.updated_at.clone(),
        db_len,
        db_mtime_ns,
        wal_len,
        wal_mtime_ns,
    })
}

fn load_panel_usage_cache(path: &std::path::Path) -> PanelUsageCache {
    let Ok(bytes) = std::fs::read(path) else {
        return PanelUsageCache {
            version: 1,
            shards: HashMap::new(),
        };
    };
    match serde_json::from_slice::<PanelUsageCache>(&bytes) {
        Ok(cache) if cache.version == 1 => cache,
        _ => PanelUsageCache {
            version: 1,
            shards: HashMap::new(),
        },
    }
}

fn save_panel_usage_cache(path: &std::path::Path, cache: &PanelUsageCache) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(cache) else {
        return;
    };
    let tmp = parent.join(format!(
        "{PANEL_USAGE_CACHE_FILE}.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, path).or_else(|_| {
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path)
        });
        let _ = std::fs::remove_file(&tmp);
    }
}

#[derive(Debug, Default)]
pub struct McpUsage {
    pub latest: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    pub failures: Vec<(String, String)>,
}

#[derive(Debug, Default, Clone)]
pub struct PanelUsage {
    pub skills: BTreeMap<String, crate::services::skill_usage::Usage>,
    pub mcp_last_used: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    pub failures: Vec<(String, String)>,
}
impl crate::db::DbManager {
    pub fn skill_usage(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        cancelled: impl Fn() -> bool,
    ) -> Result<BTreeMap<String, crate::services::skill_usage::Usage>> {
        self.with_conn(|c| crate::services::skill_usage::skill_snapshot(c, now, &cancelled))?
    }
    pub fn mcp_last_used(
        &self,
        cancelled: impl Fn() -> bool,
    ) -> Result<BTreeMap<String, chrono::DateTime<chrono::Utc>>> {
        self.with_conn(|c| crate::services::skill_usage::mcp_snapshot(c, &cancelled))?
    }
}

#[cfg(test)]
mod usage_shard_tests {
    use super::*;
    use crate::db::message_repo::ToolCallRow;
    use chrono::Utc;

    #[test]
    fn missing_manifest_retains_healthy_mcp_usage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stores = Stores::open(root.path())?;
        stores.create("healthy", Default::default())?.write(|w| {
            w.tool(&ToolCallRow {
                id: "t".into(), message_id: w.append("assistant", "searching")?,
                name: "mcp__github__search".into(), input: Some("{}".into()),
                output: Some("ok".into()), is_error: false, sort_order: 0,
            }, None)
        })?;
        stores.create("broken", Default::default())?;
        stores.fixture_shard("broken", |c| c.execute_batch("DROP TABLE deepseek_code_manifest"))??;
        let usage = stores.mcp_last_used(|| false)?;
        assert_eq!(usage.latest.keys().collect::<Vec<_>>(), [&"github".to_owned()]);
        assert_eq!(usage.failures.len(), 1);
        assert_eq!(usage.failures[0].0, "broken");
        assert!(stores.mcp_last_used(|| true).is_err(), "cancellation still stops the scan");
        Ok(())
    }

    #[test]
    fn panel_usage_combines_skill_and_mcp_in_single_scan() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stores = Stores::open(root.path())?;
        stores.create("healthy", Default::default())?.write(|w| {
            let msg = w.append("assistant", "using tools")?;
            w.tool(
                &ToolCallRow {
                    id: "t1".into(),
                    message_id: msg.clone(),
                    name: "Skill".into(),
                    input: Some(r#"{"skill":"example"}"#.into()),
                    output: Some("abcdefgh".into()),
                    is_error: false,
                    sort_order: 0,
                },
                None,
            )?;
            w.tool(
                &ToolCallRow {
                    id: "t2".into(),
                    message_id: msg,
                    name: "mcp__github__search".into(),
                    input: Some("{}".into()),
                    output: Some("ok".into()),
                    is_error: false,
                    sort_order: 1,
                },
                None,
            )
        })?;
        stores.create("broken", Default::default())?;
        stores.fixture_shard("broken", |c| {
            c.execute_batch("DROP TABLE deepseek_code_manifest")
        })??;

        let now = Utc::now();
        let combined = stores.panel_usage(now, || false)?;
        let separate_skills = stores.skill_usage(now, || false)?;
        let separate_mcp = stores.mcp_last_used(|| false)?;

        assert_eq!(combined.skills, separate_skills.totals);
        assert_eq!(combined.mcp_last_used, separate_mcp.latest);
        assert_eq!(combined.failures.len(), 1);
        assert_eq!(combined.failures[0].0, "broken");
        assert!(
            stores.panel_usage(now, || true).is_err(),
            "cancellation still stops the combined scan"
        );
        Ok(())
    }

    #[test]
    fn panel_usage_caches_unchanged_shards_and_invalidates_on_write() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stores = Stores::open(root.path())?;
        let s1 = stores.create("s1", Default::default())?;
        s1.write(|w| {
            let msg = w.append("assistant", "first")?;
            w.tool(
                &ToolCallRow {
                    id: "t1".into(),
                    message_id: msg,
                    name: "Skill".into(),
                    input: Some(r#"{"skill":"alpha"}"#.into()),
                    output: Some("12345678".into()),
                    is_error: false,
                    sort_order: 0,
                },
                None,
            )
        })?;

        let now = Utc::now();
        let first = stores.panel_usage(now, || false)?;
        assert_eq!(first.skills["alpha"].uses, 1);
        assert_eq!(first.skills["alpha"].tokens_7d, 2);

        let cache_path = stores.layout().cache_root().join(PANEL_USAGE_CACHE_FILE);
        assert!(cache_path.is_file(), "panel_usage should persist shard cache");
        let cached = load_panel_usage_cache(&cache_path);
        assert!(cached.shards.contains_key("s1"));

        // Second call hits cache and matches with both current `now` and future `now + 10d`.
        let second = stores.panel_usage(now, || false)?;
        assert_eq!(second.skills, first.skills);
        let later = stores.panel_usage(now + chrono::Duration::days(10), || false)?;
        assert_eq!(later.skills["alpha"].uses, 1);
        assert_eq!(later.skills["alpha"].tokens_7d, 0);

        // Appending a second tool call invalidates s1 and updates the totals.
        s1.write(|w| {
            let msg = w.append("assistant", "second")?;
            w.tool(
                &ToolCallRow {
                    id: "t2".into(),
                    message_id: msg,
                    name: "Skill".into(),
                    input: Some(r#"{"skill":"alpha"}"#.into()),
                    output: Some("123456789012".into()),
                    is_error: false,
                    sort_order: 0,
                },
                None,
            )
        })?;
        let updated = stores.panel_usage(Utc::now(), || false)?;
        assert_eq!(updated.skills["alpha"].uses, 2);
        assert_eq!(updated.skills["alpha"].tokens_7d, 5);
        Ok(())
    }

    #[test]
    fn missing_manifest_retains_healthy_skill_usage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stores = Stores::open(root.path())?;
        stores.create("healthy", Default::default())?.write(|w| {
            w.tool(&ToolCallRow {
                id: "t".into(), message_id: w.append("assistant", "using skill")?,
                name: "Skill".into(), input: Some(r#"{"skill":"example"}"#.into()),
                output: Some("abcdefgh".into()), is_error: false, sort_order: 0,
            }, None)
        })?;
        stores.create("broken", Default::default())?;
        stores.fixture_shard("broken", |c| c.execute_batch("DROP TABLE deepseek_code_manifest"))??;
        let usage = stores.skill_usage(Utc::now(), || false)?;
        let example = &usage.totals["example"];
        assert_eq!((example.uses, example.tokens_7d), (1, 2));
        assert!(example.last_used.is_some());
        assert_eq!(usage.failures.len(), 1);
        assert_eq!(usage.failures[0].0, "broken");
        assert!(usage.failures[0].1.contains("deepseek_code_manifest"));
        Ok(())
    }

    #[test]
    fn cancellation_and_directory_errors_are_not_partial_statistics() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stores = Stores::open(root.path())?;
        assert!(stores.skill_usage(Utc::now(), || true).unwrap_err().to_string().contains("cancelled"));
        stores.create("shard", Default::default())?;
        let stop = std::cell::Cell::new(false);
        let result = stores.scan_usage_shards(Default::default(), &|| stop.get(), |_, _| {
            stop.set(true);
            anyhow::bail!("read interrupted")
        }, |_: ()| panic!("cancelled shard merged"));
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        stores.fixture_directory(|c| c.execute_batch("PRAGMA user_version=0"))??;
        assert!(stores.skill_usage(Utc::now(), || false).unwrap_err().to_string().contains("global database format"));
        Ok(())
    }

    #[test]
    fn observing_a_v16_shard_leaves_upgrade_to_normal_admission() -> Result<()> {
        let root = tempfile::tempdir()?;
        let stores = Stores::open(root.path())?;
        let shard = stores.create("legacy", Default::default())?;
        let key = &shard.key;
        let guard = stores.key_lock(key, false, false)?;
        stores.fixture_shard(shard.id(), |c| -> Result<()> {
            let tx = c.unchecked_transaction()?;
            tx.execute_batch("DROP TABLE deepseek_code_message_trajectory_requests")?;
            let names = tx.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name GLOB 'deepseek_code_*'")?
                .query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            for name in names {
                let old = name.strip_prefix("deepseek_code_").unwrap();
                tx.execute_batch(&format!("ALTER TABLE {name} RENAME TO {old}"))?;
            }
            tx.execute_batch("CREATE TABLE message_trajectory(message_id TEXT PRIMARY KEY REFERENCES messages(id), requests_json TEXT NOT NULL); PRAGMA user_version=16;")?;
            tx.execute_batch(include_str!("session_v6.sql"))?;
            super::super::layout::verify_supported_session(&tx)?;
            let mismatch = super::super::verify_manifest(&tx, "foreign", shard.id(), shard.incarnation()).unwrap_err();
            assert!(mismatch.to_string().contains("identity mismatch"));
            tx.commit()?;
            Ok(())
        })??;
        let usage = stores.skill_usage(Utc::now(), || false)?;
        assert_eq!(usage.failures.len(), 1);
        assert!(usage.failures[0].1.contains("requires an upgrade"));
        drop(guard);
        let exclusive = stores.key_lock(key, true, false)?;
        shard.upgrade_locked()?;
        drop(exclusive);
        assert_eq!(stores.open_session(shard.id())?.incarnation(), shard.incarnation());
        assert!(stores.skill_usage(Utc::now(), || false)?.failures.is_empty());
        Ok(())
    }
}

use crate::db::message_repo;
use crate::services::context_usage::Boundary;
use serde_json::Value;
impl super::SessionRepository<'_> {
    pub(crate) fn context_boundary(&self) -> Result<Option<Boundary>> {
        self.read(|conn,session| {
        use rusqlite::OptionalExtension;
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT id, created_at FROM deepseek_code_messages WHERE conversation_id=?1 AND is_compact_boundary=1 ORDER BY sort_order DESC, rowid DESC LIMIT 1",
                [session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(id, created)| Boundary {
            id,
            created_at_ms: chrono::DateTime::parse_from_rfc3339(&created)
                .ok()
                .map(|at| at.timestamp_millis()),
        }))
    })
    }

    pub(crate) fn matching_snapshot(
        &self,
        accept: impl Fn(&Value) -> bool,
    ) -> Result<Option<Value>> {
        self.read(|conn, session| {
            let mut statement = conn.prepare(
                "SELECT t.extra_json, t.system_prompt_ref, t.tools_ref, t.system_messages_ref,
                        t.provider_reasoning_json, t.has_response_blocks, t.response_blocks_json,
                        r.response_blocks_json
                 FROM deepseek_code_message_trajectory_requests t
                 JOIN deepseek_code_messages m ON m.id = t.message_id
                 LEFT JOIN deepseek_code_model_requests r ON r.id = t.request_id
                 WHERE m.conversation_id = ?1
                   AND coalesce(t.source, 'native_engine') = 'native_engine'
                 ORDER BY m.sort_order DESC, m.created_at DESC, m.rowid DESC, t.seq DESC",
            )?;
            let mut rows = statement.query([session])?;
            while let Some(row) = rows.next()? {
                let extra: String = row.get(0)?;
                let sp: Option<String> = row.get(1)?;
                let tl: Option<String> = row.get(2)?;
                let sm: Option<String> = row.get(3)?;
                let pr: Option<String> = row.get(4)?;
                let has_rb: i64 = row.get(5)?;
                let rb: Option<String> = row.get(6)?;
                let mrb: Option<String> = row.get(7)?;
                let Ok(mut snapshot) = message_repo::hydrate_trajectory_row(
                    conn, &extra, sp, tl, sm, pr, has_rb, rb, mrb, false,
                ) else {
                    // A corrupt row may hide a newer request. Do not report stale data.
                    return Ok(None);
                };
                if accept(&snapshot) {
                    // Preserve unknown metadata on this request; never replace it
                    // with an older request merely because the old one has counts.
                    // Only the selected snapshot is expanded: restoring every row
                    // would multiply the status query's work.
                    message_repo::load_trajectory_blobs(conn, &mut snapshot)?;
                    return Ok(Some(snapshot));
                }
            }
            Ok(None)
        })
    }
    /// Every physical request belongs to one turn. Compactions can attach to a
    /// history message from an earlier turn, so their explicit turn ID wins.
    pub fn turn_usage(
        &self,
        turn: &str,
        format: Option<crate::request_usage::SdkUsageFormat>,
    ) -> Result<Value> {
        self.read(|conn, session| {
            let mut query = conn.prepare_cached(
                "SELECT r.normalized_usage,r.api_format,r.usage_json FROM deepseek_code_model_requests r
                LEFT JOIN deepseek_code_message_turns t ON t.message_id=r.message_id
                LEFT JOIN deepseek_code_request_metadata m ON m.request_id=r.id
                WHERE r.conversation_id=?1 AND r.origin_session IS NULL
                AND CASE WHEN json_extract(m.value,'$.kind')='compaction'
                    THEN json_extract(m.value,'$.turnId') ELSE t.turn_id END=?2 ORDER BY r.started_at_ms,r.rowid",
            )?;
            let mut rows = query.query([session, turn])?;
            let mut totals = UsageTotals::default();
            let mut raw = serde_json::json!({});
            while let Some(row) = rows.next()? {
                totals.add(tokens(row, 0)?);
                let protocol: Option<String> = row.get(1)?;
                if format.zip(protocol).is_some_and(|(format, api)| format.matches(&api)) {
                    if let Some(report) = row.get::<_, Option<String>>(2)? {
                        let report: Value = serde_json::from_str(&report)?;
                        if report.is_object() {
                            crate::request_usage::add_provider_report(&mut raw, report);
                        }
                    }
                }
            }
            match format {
                Some(format) => Ok(totals.tokens().sdk_usage(format, raw)),
                None if totals.tokens() == RequestTokens::default() => Ok(raw),
                None => anyhow::bail!("Missing main provider for measured turn"),
            }
        })
    }

    /// Count durable usage and merge still-live UI snapshots from the same read view.
    pub fn usage_totals(&self, live: &[Value]) -> Result<(Value, u64, u64)> {
        self.read(|c,id| {
            let tx=if c.is_autocommit() {Some(c.unchecked_transaction()?)} else {None};
            let c=tx.as_deref().unwrap_or(c);
            let mut stmt=c.prepare_cached("SELECT total_duration_ms,normalized_usage
                FROM deepseek_code_model_requests WHERE conversation_id=?1 AND origin_session IS NULL")?;
            let mut rows=stmt.query([id])?;
            let mut sum = UsageTotals::default();
            let mut ms = None::<u64>;
            while let Some(row)=rows.next()? {
                sum.add(tokens(row,1)?);
                if let Some(elapsed) = row.get::<_,Option<u64>>(0)? {
                    ms = Some(ms.unwrap_or(0).saturating_add(elapsed));
                }
            }
            let mut saved=c.prepare_cached("SELECT 1 FROM deepseek_code_model_requests WHERE id=?1 AND conversation_id=?2")?;
            let mut seen = std::collections::HashSet::new();
            for snapshot in live.iter().rev() {
                let Some(request) = snapshot["id"].as_str() else { continue };
                if snapshot["originSession"].is_null() && seen.insert(request) && !saved.exists([request,id])? {
                    sum.add(RequestTokens::from_snapshot(snapshot));
                    if let Some(elapsed) = snapshot["totalDurationMs"].as_u64() {
                        ms = Some(ms.unwrap_or(0).saturating_add(elapsed));
                    }
                }
            }
            let mut usage = sum.report();
            usage["session_id"] = serde_json::json!(id);
            usage["duration_ms"] = serde_json::json!(ms);
            let input = usage["input_including_cache"].as_u64().unwrap_or(0);
            let output = usage["output"].as_u64().unwrap_or(0);
            Ok((usage,input,output))
        })
    }
}

impl super::SessionRepository<'_> {
    pub fn cost(&self, config: &crate::config::AppConfig) -> Result<serde_json::Value> {
        self.read(|conn, id| crate::services::usage::cost_snapshot(conn, id, config))
    }

    pub fn current_usage(&self) -> Result<Option<serde_json::Value>> {
        self.read(crate::services::statusline_setup::current_usage)
    }
}
