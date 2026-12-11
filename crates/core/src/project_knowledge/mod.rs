//! Read-only project maps. Nothing here installs a prompt or changes a project file.
mod git;
mod hints;
mod parse;
mod render;
mod stale;
#[cfg(test)]
mod tests;

use crate::{db::session_store::GlobalSetting, project_records::visit, services::ServiceContext};
pub use git::busy_areas;
pub(crate) use hints::CardHints;
pub(crate) use render::render_with_editors;
pub use render::{render, render_report, Rendered, PROJECT_KNOWLEDGE_LEAD_IN};
pub use stale::{card_staleness, Stale};
use std::path::{Path, PathBuf};

pub const DIRECTORY: &str = ".agents/knowledge";
pub const MAX_OVERVIEW_BYTES: usize = 6 * 1024;
pub const MAX_CARD_BYTES: usize = 8 * 1024;
pub use crate::experience::{MAX_ENTRIES, MAX_INDEX_BYTES};
const SETTING: &str = "knowledge.enabled";

#[derive(Debug)]
pub struct Card {
    pub name: String,
    pub description: String,
    pub relative_path: String,
    pub paths: Vec<String>,
    pub symbols: Vec<String>,
    pub verified_at: Option<String>,
    pub stale: Vec<Stale>,
    patterns: Vec<glob::Pattern>,
}

impl Card {
    fn covers(&self, path: &str) -> bool {
        let options = glob::MatchOptions {
            require_literal_separator: true,
            ..Default::default()
        };
        self.patterns.iter().any(|p| p.matches_with(path, options))
    }
}

#[derive(Debug)]
pub struct Area {
    pub line: usize,
    pub name: String,
    pub paths: Vec<String>,
    pub card: Option<String>,
    pub stale: Vec<Stale>,
}

#[derive(Debug)]
pub struct Overview {
    pub relative_path: String,
    pub size: usize,
    pub body: String,
    pub verified_at: Option<String>,
    pub watch: Vec<String>,
    pub areas: Vec<Area>,
    pub stale: Vec<Stale>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub overview: Option<Overview>,
    pub cards: Vec<Card>,
    pub skipped: Vec<(PathBuf, String)>,
}

impl Scan {
    pub fn cards_covering(&self, path: &str) -> Vec<&Card> {
        self.cards.iter().filter(|c| c.covers(path)).collect()
    }
}

pub fn scan(workspace: &Path) -> Scan {
    scan_with_symbols(workspace, |_| None)
}

pub fn scan_with_symbols(workspace: &Path, symbol_exists: impl Fn(&str) -> Option<bool>) -> Scan {
    let mut scan = Scan::default();
    scan.skipped = visit(workspace, DIRECTORY, |dir, name, path| {
        let overview = name == "OVERVIEW.md";
        if !overview && !crate::memory::files::valid_filename(name) {
            return if name.ends_with(".md") {
                Err("invalid card filename".into())
            } else {
                Ok(())
            };
        }
        let relative = path
            .strip_prefix(workspace)
            .map_err(|_| "outside workspace")?
            .to_string_lossy()
            .replace('\\', "/");
        if relative.chars().any(char::is_control) {
            return Err("invalid record path".into());
        }
        let limit = if overview {
            MAX_OVERVIEW_BYTES
        } else {
            MAX_CARD_BYTES
        };
        let file = dir.open_read(name).map_err(|e| e.to_string())?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        if size > limit as u64 {
            return Err(format!("{size} bytes exceeds {limit} byte limit"));
        }
        let bytes = dir
            .read(name, limit)
            .map_err(|e| e.to_string())?
            .ok_or("file disappeared")?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "not UTF-8")?
            .replace("\r\n", "\n");
        let (map, body) = parse::document(&text)?;
        if overview {
            let item = parse::overview(relative, bytes.len(), map, body)?;
            // visit traverses root before children, then children alphabetically.
            scan.overview.get_or_insert(item);
        } else {
            scan.cards.push(parse::card(relative, map)?);
        }
        Ok(())
    });
    scan.cards.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| {
                a.relative_path
                    .matches('/')
                    .count()
                    .cmp(&b.relative_path.matches('/').count())
            })
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });
    scan.cards.dedup_by(|a, b| a.name == b.name);
    for card in scan.cards.drain(MAX_ENTRIES.min(scan.cards.len())..) {
        scan.skipped.push((
            workspace.join(card.relative_path),
            format!("card limit {MAX_ENTRIES}"),
        ));
    }
    scan.skipped.sort();
    stale::check(workspace, &mut scan, symbol_exists);
    scan
}

pub fn enabled(context: &ServiceContext) -> bool {
    context
        .global_setting(GlobalSetting::MachinePreference(SETTING))
        .ok()
        .flatten()
        .unwrap_or(false)
}

pub fn set_enabled(context: &ServiceContext, enabled: bool) -> anyhow::Result<()> {
    context.save_global_setting(GlobalSetting::MachinePreference(SETTING), &enabled)
}
