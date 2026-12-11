use super::*;
use std::process::Command;

fn git(p: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(p)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[test]
fn committed_dirty_and_untracked_changes_watch_and_map_reasons() {
    let ws = tempdir().unwrap();
    let root = ws.path();
    git(root, &["init", "-q"]);
    let p = &root.join("subproject");
    write(p, "src/main.rs", "one");
    write(p, "manifest", "first");
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    write(p, &format!("{DIRECTORY}/route.md"), card("route", &base));
    write(
        p,
        &format!("{DIRECTORY}/OVERVIEW.md"),
        overview(
            "Area map",
            &base,
            "- Flow: src → route.md\n- Old: dead → lost.md\n",
        ),
    );
    assert!(scan(p).cards[0].stale.is_empty());
    write(p, "src/main.rs", "two");
    git(p, &["commit", "-qam", "edit"]);
    assert_eq!(scan(p).cards[0].stale, [Stale::Changed(1)]);
    write(p, "src/main.rs", "three");
    write(p, "src/new/a.rs", "untracked");
    write(p, "manifest", "second");
    let scan = scan_with_symbols(p, |s| Some(s != "Route::end"));
    assert_eq!(
        scan.cards[0].stale,
        [Stale::Changed(2), Stale::MissingSymbol("Route::end".into())]
    );
    let o = scan.overview.unwrap();
    assert_eq!(o.stale, [Stale::Changed(1)]);
    assert_eq!(o.areas[0].stale, scan.cards[0].stale);
    assert_eq!(
        o.areas[1].stale,
        [
            Stale::DeadPath("dead".into()),
            Stale::MissingCard("lost.md".into())
        ]
    );
    let rendered = render(Some(&o), &scan.cards);
    assert!(rendered
        .lines()
        .nth(2)
        .unwrap()
        .starts_with("[overview stale: 1 file changed"));
    assert!(rendered
        .contains("- Flow: src → route.md [stale: 2 files changed; symbol Route::end missing]"));
}

#[test]
fn missing_unknown_and_nonancestor_bases_are_not_fresh() {
    let ws = tempdir().unwrap();
    let p = ws.path();
    git(p, &["init", "-q"]);
    git(p, &["commit", "--allow-empty", "-qm", "base"]);
    let tree = git(p, &["rev-parse", "HEAD^{tree}"]);
    let side = git(p, &["commit-tree", &tree, "-m", "unrelated"]);
    for base in ["", "deadbeef", &side] {
        write(
            p,
            &format!("{DIRECTORY}/route.md"),
            card("route", base).replace("verified_at: \n", ""),
        );
        assert_eq!(scan(p).cards[0].stale, [Stale::UnknownBase]);
    }
}

#[test]
fn busy_areas_rank_commits_not_files_and_exclude_covered_directories() {
    let ws = tempdir().unwrap();
    let p = ws.path();
    git(p, &["init", "-q"]);
    for name in [
        "a/one",
        "a/two",
        "b/one",
        "c/one",
        "d/one",
        "e/one",
        "f/one",
        "src/api/one.rs",
    ] {
        write(p, name, "v1");
    }
    git(p, &["add", "."]);
    git(p, &["commit", "-qm", "base"]);
    write(p, "e/one", "v2");
    git(p, &["commit", "-qam", "edit"]);
    write(p, &format!("{DIRECTORY}/route.md"), card("route", "abcd"));
    let areas = busy_areas(p, &scan(p).cards).unwrap();
    assert_eq!(
        areas,
        [
            ("e".into(), 2),
            ("a".into(), 1),
            ("b".into(), 1),
            ("c".into(), 1),
            ("d".into(), 1)
        ]
    );
}

#[test]
fn render_budgets_keep_whole_lines_or_replace_entire_card_index() {
    let ws = tempdir().unwrap();
    let p = ws.path();
    write(p, &format!("{DIRECTORY}/route.md"), card("route", "abcd"));
    let s = scan(p);
    let text = render(None, &s.cards);
    assert!(text.contains(
        "After exploring, create .agents/knowledge/OVERVIEW.md in the user's language using the topics above.\n- .agents/knowledge/route.md | When changing routes [stale: unknown base]"
    ));
    assert!(!text.contains("private card body"));
    for i in 0..80 {
        write(
            p,
            &format!("{DIRECTORY}/c{i}.md"),
            card(&format!("c{i}"), "abcd"),
        );
    }
    let text = render(None, &scan(p).cards);
    assert!(text.contains("81 cards, too many to list. Grep .agents/knowledge/"));
    assert!(!text.contains("routes"));
    let mut file = overview("Area map", "abcd", "- Flow: src → route.md\n");
    file.push_str(&"z".repeat(MAX_OVERVIEW_BYTES - file.len()));
    write(p, &format!("{DIRECTORY}/OVERVIEW.md"), file);
    let s = scan(p);
    let text = render(s.overview.as_ref(), &s.cards);
    assert!(text.len() <= MAX_OVERVIEW_BYTES);
    assert!(text.ends_with("\n[overview truncated: read .agents/knowledge/OVERVIEW.md]"));
    assert!(!text.contains('z'));
}
