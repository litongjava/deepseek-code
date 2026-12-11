use anyhow::{ensure, Result};
use deepseek_code_core::{
    project_knowledge::{self as knowledge, Stale},
    runtime::RuntimePaths,
};
use std::path::Path;

fn state(reasons: &[Stale]) -> String {
    if reasons.is_empty() {
        "fresh".into()
    } else {
        reasons
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

pub(super) fn report(root: &Path, paths: &RuntimePaths) -> Result<(Vec<String>, bool)> {
    let enabled = knowledge::enabled(&crate::services::context(paths)?);
    let scan = knowledge::scan(root);
    let costs = knowledge::render_report(scan.overview.as_ref(), &scan.cards).context_tokens;
    let mut rows = vec![format!(
        "Project knowledge: {}",
        if enabled { "on" } else { "off for sessions" }
    )];
    let mut invalid = false;
    if let Some(o) = &scan.overview {
        invalid = o.is_stale();
        rows.push(format!(
            "Overview: {} ({} bytes; {})",
            o.relative_path,
            o.size,
            if invalid { "stale" } else { "fresh" }
        ));
        if !o.stale.is_empty() {
            rows.push(format!("  watch: {}", state(&o.stale)));
        }
        for a in &o.areas {
            if !a.stale.is_empty() {
                rows.push(format!("  {}: {}", a.name, state(&a.stale)));
            }
        }
    } else if scan.skipped.iter().any(|(p, _)| p.ends_with("OVERVIEW.md")) {
        rows.push("Overview: present but skipped (see below)".into());
    } else {
        rows.push("Overview: absent".into());
    }
    rows.push("name | file | stale | estimated context tokens".into());
    for c in &scan.cards {
        let cost = if enabled {
            costs.get(&c.relative_path).copied().unwrap_or_default()
        } else {
            0
        };
        rows.push(format!(
            "{} | {} | {} | {cost}",
            c.name,
            c.relative_path,
            state(&c.stale)
        ));
    }
    for (p, reason) in &scan.skipped {
        invalid |= p.extension().is_some_and(|ext| ext == "md");
        rows.push(format!(
            "Skipped {}: {reason}",
            p.strip_prefix(root).unwrap_or(p).display()
        ));
    }
    rows.push("Busy areas without a card (commits in the last 30 days):".into());
    match knowledge::busy_areas(root, &scan.cards) {
        Some(areas) if areas.is_empty() => rows.push("  none".into()),
        Some(areas) => rows.extend(areas.into_iter().map(|(dir, n)| format!("  {dir}: {n}"))),
        None => rows.push("  Git history unavailable".into()),
    }
    // Never print terminal control sequences from Git filenames or parser errors.
    Ok((
        rows.into_iter()
            .map(|s| s.replace(char::is_control, "?"))
            .collect(),
        invalid,
    ))
}

pub(crate) fn run(root: &Path, paths: &RuntimePaths, strict: bool) -> Result<()> {
    let (rows, invalid) = report(root, paths)?;
    println!("{}", rows.join("\n"));
    ensure!(
        !strict || !invalid,
        "Project knowledge failed strict checks"
    );
    Ok(())
}
