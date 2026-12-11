use super::*;
use std::fs;
use tempfile::tempdir;
mod history;
mod session;

fn write(ws: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let file = ws.join(rel);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, bytes).unwrap();
}
fn card(name: &str, base: &str) -> String {
    format!("---\nname: {name}\ndescription: When changing routes\npaths: src/**/*.rs, app.js\nsymbols: start, Route::end\nverified_at: {base}\n---\nprivate card body\n")
}
fn overview(heading: &str, base: &str, body: &str) -> String {
    format!("---\nname: overview\nverified_at: {base}\nwatch: manifest, crates/*/manifest\n---\n## {heading}\n{body}")
}

#[test]
fn fields_scan_depth_root_precedence_and_glob_coverage() {
    let ws = tempdir().unwrap();
    let p = ws.path();
    for (dir, name) in [
        ("docs/", "route"),
        ("", "route"),
        ("docs/", "other"),
        ("docs/sub/", "deep"),
    ] {
        write(
            p,
            &format!("{dir}{DIRECTORY}/{name}.md"),
            card(name, "abcd"),
        );
    }
    let scan = scan(p);
    assert!(scan.skipped.is_empty());
    assert_eq!(scan.cards.len(), 2);
    let c = &scan.cards[1];
    assert_eq!(c.relative_path, ".agents/knowledge/route.md");
    assert_eq!(c.verified_at.as_deref(), Some("abcd"));
    assert_eq!(c.symbols, ["start", "Route::end"]);
    assert_eq!(c.paths, ["src/**/*.rs", "app.js"]);
    for path in ["src/api/v1.rs", "src/app.rs", "app.js"] {
        assert_eq!(scan.cards_covering(path).len(), 2, "{path}");
    }
    assert!(scan.cards_covering("other/app.js").is_empty());
}

#[test]
fn skips_bad_yaml_non_utf8_and_files_over_byte_caps() {
    let ws = tempdir().unwrap();
    let p = ws.path();
    let mut full = card("ok", "abcd");
    full.push_str(&"x".repeat(MAX_CARD_BYTES - full.len()));
    write(p, &format!("{DIRECTORY}/ok.md"), &full);
    write(p, &format!("{DIRECTORY}/large.md"), full + "x");
    write(
        p,
        &format!("{DIRECTORY}/OVERVIEW.md"),
        vec![b'x'; MAX_OVERVIEW_BYTES + 1],
    );
    write(p, &format!("{DIRECTORY}/bad.md"), [0xff]);
    write(
        p,
        &format!("{DIRECTORY}/missing.md"),
        "---\nname: lost\n---\n",
    );
    let scan = scan(p);
    assert!(scan.overview.is_none());
    assert_eq!(scan.cards.len(), 1);
    for reason in ["8193 bytes", "6145 bytes", "not UTF-8", "description"] {
        assert!(scan.skipped.iter().any(|(_, r)| r.contains(reason)));
    }
}

#[test]
fn count_limit_reports_overflow_after_deduplication() {
    let ws = tempdir().unwrap();
    for i in 0..=MAX_ENTRIES {
        let name = format!("c{i:03}");
        write(
            ws.path(),
            &format!("{DIRECTORY}/{name}.md"),
            card(&name, "abcd"),
        );
    }
    let scan = scan(ws.path());
    assert_eq!(scan.cards.len(), MAX_ENTRIES);
    assert!(scan.skipped[0].1.contains("card limit"));
}

#[cfg(unix)]
#[test]
fn never_reads_linked_file_or_scope() {
    use std::os::unix::fs::symlink;
    let ws = tempdir().unwrap();
    let p = ws.path();
    let other = tempdir().unwrap();
    write(other.path(), "knowledge/link.md", card("outside", "abcd"));
    fs::create_dir_all(p.join(DIRECTORY)).unwrap();
    fs::create_dir(p.join("child")).unwrap();
    symlink(other.path(), p.join("child/.agents")).unwrap();
    symlink(
        other.path().join("knowledge/link.md"),
        p.join(DIRECTORY).join("link.md"),
    )
    .unwrap();
    let scan = scan(p);
    assert!(scan.cards.is_empty());
    assert_eq!(scan.skipped.len(), 1);
    assert_eq!(scan.skipped[0].1, "symlink");
}

#[test]
fn map_items_need_no_specific_heading_and_only_items_get_stale_marks() {
    let ws = tempdir().unwrap();
    let p = ws.path();
    let route = "- Router: src, entry:x→y → route.md";
    let notes = "- Notes: .agents → (no card) [stale: old → note]";
    let prose = "Session::turn → prepare_turn\n- flow: a → b.rs\n- a → b.md\n- aside: a → route.md [stale] then more\n```md\n- Example: missing → fake.md\n```\n";
    for heading in ["## Gebietskarte\n", ""] {
        write(
            p,
            &format!("{DIRECTORY}/OVERVIEW.md"),
            format!(
                "---\nname: overview\nwatch: manifest\n---\n{heading}{route}\n{prose}{notes}\n"
            ),
        );
        let scan = scan(p);
        let o = scan.overview.unwrap();
        assert_eq!(o.areas.len(), 2);
        assert_eq!(o.areas[0].paths, ["src", "entry:x→y"]);
        assert_eq!(o.areas[0].card.as_deref(), Some("route.md"));
        assert_eq!(o.areas[1].name, "Notes");
        assert_eq!(o.areas[1].card, None);
        let text = render(Some(&o), &scan.cards);
        assert!(text.contains(&format!("{heading}{route} [stale: missing path src; missing path entry:x→y; missing card route.md]\n{prose}{notes}\n")));
    }
}

#[test]
fn switch_defaults_off_and_persists_independently() {
    let ws = tempdir().unwrap();
    let ctx = || crate::services::session_messages::context(ws.path()).unwrap();
    assert!(!enabled(&ctx()));
    set_enabled(&ctx(), true).unwrap();
    assert!(enabled(&ctx()));
    set_enabled(&ctx(), false).unwrap();
    assert!(!enabled(&ctx()));
    assert!(crate::experience::enabled(&ctx()));
}
