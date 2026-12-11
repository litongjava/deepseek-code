use super::{frozen_reminder, set_changes, store_frozen_reminder};
use crate::tools::ToolDefinition;
use crate::{project_knowledge as knowledge, session_files as files};
use std::path::{Path, PathBuf};

pub(crate) struct Turn {
    scan: Option<knowledge::Scan>,
    block_path: PathBuf,
    hints_path: PathBuf,
    pub changes: Vec<String>,
}

fn editing_instruction(tools: &[ToolDefinition]) -> &'static str {
    let has = |name| tools.iter().any(|tool| tool.name == name);
    if has("ApplyPatch") {
        return "use ApplyPatch";
    }
    match (has("Write"), has("Edit")) {
        (true, true) => "use Write (new file) and Edit (existing file)",
        (true, false) => "use Write for a new file",
        (false, true) => "use Edit for an existing file",
        (false, false) => "if editing is unavailable, report the needed change",
    }
}

impl Turn {
    /// Resolve editors only for a new, nonempty prefix, after the executor's
    /// tool catalog has applied the session profile and agent restrictions.
    pub(crate) fn finish(
        self,
        tools: impl FnOnce() -> anyhow::Result<Vec<ToolDefinition>>,
    ) -> anyhow::Result<(Option<String>, Option<knowledge::CardHints>)> {
        let block = match frozen_reminder(&self.block_path) {
            // A disabled session must not send an earlier opt-in's frozen block.
            Some(saved) => saved.filter(|_| self.scan.is_some()),
            None => {
                let block = match &self.scan {
                    Some(s) if s.overview.is_some() || !s.cards.is_empty() => {
                        let editors = editing_instruction(&tools()?);
                        let text =
                            knowledge::render_with_editors(s.overview.as_ref(), &s.cards, editors)
                                .text;
                        Some(format!("<system-reminder>\n{text}\n</system-reminder>"))
                    }
                    _ => None,
                };
                store_frozen_reminder(&self.block_path, &block);
                block
            }
        };
        let hints = self
            .scan
            .filter(|s| !s.cards.is_empty())
            .map(|s| knowledge::CardHints::load(s, self.hints_path));
        Ok((block, hints))
    }
}

/// Only the block is frozen forever. The change baseline advances on real user
/// turns (not history replay); tool results share this turn's already-checked cards.
pub(crate) fn prepare(
    root: &Path,
    session: &str,
    workspace: Option<&Path>,
    enabled: bool,
    observe_changes: bool,
) -> Turn {
    let scan = workspace.filter(|_| enabled).map(knowledge::scan);
    let changes = scan
        .as_ref()
        .filter(|_| observe_changes)
        .map(|scan| changes(root, session, scan))
        .unwrap_or_default();
    Turn {
        scan,
        block_path: files::environment_file(root, session, files::KNOWLEDGE_BLOCK),
        hints_path: files::environment_file(root, session, files::KNOWLEDGE_HINTS),
        changes,
    }
}

fn changes(root: &Path, session: &str, scan: &knowledge::Scan) -> Vec<String> {
    let names = scan
        .cards
        .iter()
        .map(|c| c.name.clone())
        .collect::<Vec<_>>();
    let (added, removed) = set_changes(root, session, files::SET_CHANGE_KNOWLEDGE, &names);
    let mut lines = Vec::new();
    if !added.is_empty() {
        lines.push("New knowledge:".into());
        lines.extend(
            scan.cards
                .iter()
                .filter(|c| added.contains(&c.name))
                .map(|c| c.index_line()),
        );
    }
    if !removed.is_empty() {
        lines.push(format!("Removed knowledge: {}", removed.join(", ")));
    }
    let path = files::environment_file(root, session, files::KNOWLEDGE_OVERVIEW);
    let current = scan.overview.as_ref().map(|o| o.body.clone());
    let previous = frozen_reminder(&path);
    if previous.as_ref() != Some(&current) {
        store_frozen_reminder(&path, &current);
        if let Some(before) = previous {
            lines.push("Overview updated:".into());
            let patch = diffy::create_patch(
                before.as_deref().unwrap_or(""),
                current.as_deref().unwrap_or(""),
            );
            lines.extend(
                patch
                    .hunks()
                    .iter()
                    .flat_map(|h| h.lines())
                    .filter_map(|l| match l {
                        diffy::Line::Insert(line) => Some(line.trim_end_matches('\n').to_owned()),
                        _ => None,
                    }),
            );
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_omits_project_knowledge_block_changes_and_hints() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ctx = crate::services::session_messages::context(root.path()).unwrap();
        let cards = ws.path().join(".agents/knowledge");
        std::fs::create_dir_all(&cards).unwrap();
        let card = |name| {
            std::fs::write(
                cards.join(format!("{name}.md")),
                format!("---\nname: {name}\ndescription: Routes\npaths: src/**\n---\n"),
            )
            .unwrap();
        };
        card("routes");
        let turn = |id| {
            prepare(
                root.path(),
                id,
                Some(ws.path()),
                knowledge::enabled(&ctx),
                true,
            )
        };
        let assert_off = |id| {
            let t = turn(id);
            assert!(t.changes.is_empty());
            assert!(matches!(
                t.finish(|| panic!("no catalog needed")).unwrap(),
                (None, None)
            ));
        };
        assert_off("default");
        knowledge::set_enabled(&ctx, true).unwrap();
        let (frozen, hints) = turn("opt-in").finish(|| Ok(Vec::new())).unwrap();
        assert!(frozen.is_some() && hints.is_some());
        card("new");
        knowledge::set_enabled(&ctx, false).unwrap();
        assert_off("opt-in");
        knowledge::set_enabled(&ctx, true).unwrap();
        assert_eq!(
            turn("opt-in")
                .finish(|| panic!("already frozen"))
                .unwrap()
                .0,
            frozen
        );
    }
}
