//! Advisory coverage of model-visible source. Unlike file read stamps this is
//! never persisted and never used to authorize writes.
use super::{stamp, Stamp};
use crate::db::session_store::HistoryAddress;
use serde_json::Value;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(super) fn file_header(line: &str) -> Option<&str> {
    Some(line.strip_prefix("**`")?.split_once("`**")?.0)
}

pub(super) fn numbered_line(line: &str) -> Option<(usize, &str)> {
    let (number, source) = line.split_once('\t')?;
    Some((number.trim().parse().ok()?, source))
}

#[derive(Clone, Default)]
pub(in crate::native_engine) struct CodegraphViews(Arc<Mutex<VecDeque<View>>>);

struct View {
    file: PathBuf,
    stamp: Stamp,
    ranges: Vec<(usize, usize)>,
}

impl CodegraphViews {
    // A new executor is built each turn. Keep a bounded in-process window,
    // scoped to the store and session incarnation, not just the workspace.
    pub(in crate::native_engine) fn for_session(key: HistoryAddress) -> Self {
        static RECENT: Mutex<VecDeque<(HistoryAddress, CodegraphViews)>> =
            Mutex::new(VecDeque::new());
        let mut recent = RECENT.lock().unwrap();
        let views = recent
            .iter()
            .position(|(k, _)| *k == key)
            .and_then(|i| recent.remove(i))
            .map(|(_, v)| v)
            .unwrap_or_default();
        recent.push_front((key, views.clone()));
        recent.truncate(64);
        views
    }

    pub(in crate::native_engine) fn record(&self, root: &Path, preview: &str) {
        let Ok(root) = root.canonicalize() else {
            return;
        };
        let mut path = None;
        let mut fenced = false;
        let mut ranges = Vec::new();
        for line in preview
            .lines()
            .skip_while(|line| *line != "**Source Code**")
            .chain(["```"])
        {
            if fenced {
                if line.starts_with("```")
                    || line.starts_with("... (output truncated;")
                    || line.starts_with("... (capture truncated;")
                {
                    // A clipped middle may contain a different file header. Do
                    // not attribute its unlabelled tail to the previous file.
                    if let Some(file) = path.take() {
                        self.merge(file, std::mem::take(&mut ranges));
                    }
                    fenced = false;
                } else if let Some((n, _)) = numbered_line(line) {
                    if n > 0 {
                        ranges.push((n, n));
                    }
                }
            } else if let Some(name) = file_header(line) {
                path = root
                    .join(name)
                    .canonicalize()
                    .ok()
                    .filter(|p| p.starts_with(&root));
            } else if line.starts_with("```") && path.is_some() {
                fenced = true;
            }
        }
    }

    fn merge(&self, file: PathBuf, mut ranges: Vec<(usize, usize)>) {
        if ranges.is_empty() {
            return;
        }
        let Some(stamp) = stamp(&file) else { return };
        let mut files = self.0.lock().unwrap();
        if let Some(previous) = files
            .iter()
            .position(|v| v.file == file)
            .and_then(|i| files.remove(i))
        {
            if stamp == previous.stamp {
                ranges.extend(previous.ranges);
            }
        }
        ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut().filter(|r| start <= r.1.saturating_add(1)) {
                last.1 = end.max(last.1);
            } else {
                merged.push((start, end));
            }
        }
        files.push_front(View {
            file,
            stamp,
            ranges: merged,
        });
        files.truncate(128);
    }

    pub(in crate::native_engine) fn forget(&self, file: &Path) {
        self.0.lock().unwrap().retain(|v| v.file != file);
    }

    pub(in crate::native_engine) fn annotate(&self, cwd: &Path, input: &Value, result: &mut Value) {
        let mut hints = Vec::new();
        if let (Some(entries), Some(rows)) = (input["files"].as_array(), result["files"].as_array())
        {
            for (entry, row) in entries.iter().zip(rows) {
                if let Some(total) = row["lines"].as_u64().filter(|_| row["ok"] == true) {
                    if let Some(hint) = self.hint(cwd, entry, total as usize) {
                        hints.push(format!(
                            "{}: {hint}",
                            row["file_path"].as_str().unwrap_or_default()
                        ));
                    }
                }
            }
        } else if let Some(total) = result["lines"].as_u64() {
            hints.extend(self.hint(cwd, input, total as usize));
        }
        if let Some(Value::String(body)) = result.get_mut("content") {
            for hint in hints {
                body.push('\n');
                body.push_str(&hint);
            }
        }
    }

    fn hint(&self, cwd: &Path, input: &Value, total: usize) -> Option<String> {
        let mut files = self.0.lock().unwrap();
        if files.is_empty() {
            return None;
        }
        let file = cwd.join(input["file_path"].as_str()?).canonicalize().ok()?;
        let i = files.iter().position(|v| v.file == file)?;
        let view = &files[i];
        if stamp(&file) != Some(view.stamp) {
            files.remove(i);
            return None;
        }
        let start = (input["offset"].as_u64().unwrap_or(1) as usize).max(1);
        let end = (start - 1)
            .saturating_add(input["limit"].as_u64().unwrap_or(2000) as usize)
            .min(total);
        if start > end {
            return None;
        }
        let covered: usize = view
            .ranges
            .iter()
            .map(|&(a, b)| b.min(end).saturating_sub(a.max(start) - 1))
            .sum();
        if (!input["offset"].is_null() || !input["limit"].is_null())
            && covered <= (end - start + 1) / 2
        {
            return None;
        }
        let ranges = view
            .ranges
            .iter()
            .map(|(a, b)| format!("{a}-{b}"))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("CodeGraph already returned lines {ranges} of this file in this session; next time Read only the lines outside those ranges (offset/limit)."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codegraph_ranges_merge_across_calls_without_crossing_files_or_preview_cuts() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "listed.rs"] {
            std::fs::write(dir.path().join(name), "one\ntwo\nthree\nfour\nfive").unwrap();
        }
        let views = CodegraphViews::default();
        let hint = |name| views.hint(dir.path(), &json!({"file_path":name}), 5);
        views.record(dir.path(), "**`listed.rs`**\n```rs\n1\tone\n```\n**Source Code**\n**`a.rs`** — first\n```rs\n 1\tone\n... (gap: omitted:3) ...\n4\tfour\n... (output truncated; 12345 bytes before preview) ...\n3\tthree\n```\n**`b.rs`**\n```rs\n3\tthree\n```");
        views.record(
            dir.path(),
            "**Source Code**\n**`a.rs`**\n```rs\n2\ttwo\n4\tfour\n```",
        );
        assert!(hint("a.rs").unwrap().contains("lines 1-2, 4-4 of"));
        assert!(hint("b.rs").unwrap().contains("lines 3-3 of"));
        assert!(hint("listed.rs").is_none());
        std::fs::write(dir.path().join("a.rs"), "new content").unwrap();
        assert!(hint("a.rs").is_none());
        assert!(hint("b.rs").is_some());
    }

    #[test]
    fn codegraph_views_survive_new_executors_but_not_a_different_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "a").unwrap();
        let mut key = HistoryAddress {
            store: uuid::Uuid::new_v4().to_string(),
            session: "one".into(),
            incarnation: "first".into(),
        };
        let input = json!({"file_path":"a.rs"});
        let hint = |key| CodegraphViews::for_session(key).hint(dir.path(), &input, 1);
        CodegraphViews::for_session(key.clone())
            .record(dir.path(), "**Source Code**\n**`a.rs`**\n```\n1\ta\n```");
        assert!(hint(key.clone()).is_some());
        key.session = "two".into();
        assert!(hint(key.clone()).is_none());
        key.session = "one".into();
        key.incarnation = "second".into();
        assert!(hint(key).is_none());
    }
}
