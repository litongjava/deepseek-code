use super::*;
use crate::prompt::{first_message_reminders, knowledge::prepare, SessionReminders};
use serde_json::json;

#[test]
fn knowledge_freezes_absence_for_empty_disabled_and_internal_sessions() {
    let (root, ws) = (tempdir().unwrap(), tempdir().unwrap());
    let turn = |id, path, enabled| prepare(root.path(), id, path, enabled, true);
    let finish =
        |turn: crate::prompt::knowledge::Turn| turn.finish(|| panic!("no catalog needed")).unwrap();
    assert!(finish(turn("empty", Some(ws.path()), true)).0.is_none());
    write(ws.path(), ".agents/knowledge/a.md", card("a", "abcd"));
    for (id, path, enabled) in [("off", Some(ws.path()), false), ("internal", None, true)] {
        let t = turn(id, path, enabled);
        assert!(t.changes.is_empty());
        assert!(matches!(finish(t), (None, None)));
    }
    for id in ["empty", "off", "internal"] {
        assert!(finish(turn(id, Some(ws.path()), true)).0.is_none());
    }
}

#[test]
fn frozen_block_follows_experience_and_only_new_overview_lines_are_announced() {
    let (root, ws) = (tempdir().unwrap(), tempdir().unwrap());
    let p = ws.path();
    let map = |body| {
        write(
            p,
            ".agents/knowledge/OVERVIEW.md",
            overview("Area map", "abcd", body),
        )
    };
    let turn = |observe| prepare(root.path(), "s", Some(p), true, observe);
    map("unchanged\nrepeat\nold\nrepeat\n");
    write(p, ".agents/knowledge/a.md", card("a", "abcd"));
    let first = turn(true);
    assert!(first.changes.is_empty());
    let (first_block, _) = first.finish(|| Ok(Vec::new())).unwrap();
    let blocks = first_message_reminders(SessionReminders {
        experience: Some("Experience".into()),
        knowledge: first_block.clone(),
        loadable_tools: Some("Tools".into()),
        ..Default::default()
    });
    assert_eq!(blocks.len(), 3);
    assert_eq!(blocks[0], "Experience");
    assert!(blocks[1].starts_with("<system-reminder>\n# Project knowledge\n"));
    assert!(blocks[1].contains("unchanged\nrepeat\nold\nrepeat"));
    assert!(blocks[1].ends_with("</system-reminder>"));
    assert_eq!(blocks[2], "Tools");
    fs::remove_file(p.join(".agents/knowledge/a.md")).unwrap();
    write(p, ".agents/knowledge/b.md", card("b", "abcd"));
    map("unchanged\nrepeat\nnew\nrepeat\nadded\n");
    assert!(turn(false).changes.is_empty()); // replay doesn't consume the delta
    let next = turn(true);
    assert_eq!(
        next.changes,
        [
            "New knowledge:",
            "- .agents/knowledge/b.md | When changing routes [stale: unknown base]",
            "Removed knowledge: a",
            "Overview updated:",
            "new",
            "added"
        ]
    );
    assert_eq!(
        next.finish(|| panic!("already frozen")).unwrap().0,
        first_block
    );
    assert!(turn(true).changes.is_empty());
}

#[test]
fn lead_in_names_only_offered_editors_and_fits_the_byte_budget() {
    let (root, ws) = (tempdir().unwrap(), tempdir().unwrap());
    write(ws.path(), ".agents/knowledge/a.md", card("a", "abcd"));
    for (id, offered, instruction) in [
        (
            "patch",
            vec!["Write", "Edit", "ApplyPatch"],
            "use ApplyPatch",
        ),
        (
            "pair",
            vec!["Write", "Edit"],
            "use Write to create and Read, then Edit to update",
        ),
        ("write", vec!["Write"], "use Write to create"),
        ("edit", vec!["Edit"], "Read, then Edit to update"),
        ("read", vec!["Read"], "report the needed change"),
    ] {
        let t = || prepare(root.path(), id, Some(ws.path()), true, true);
        let tools = || {
            Ok(crate::tools::get_tool_definitions()
                .into_iter()
                .filter(|t| offered.contains(&t.name.as_str()))
                .collect())
        };
        let block = t().finish(tools).unwrap().0.unwrap();
        let (lead_in, _) = block.split_once("\n- .agents/knowledge/a.md").unwrap();
        assert!(lead_in.len() < 1600, "{} bytes", lead_in.len());
        assert!(lead_in.contains(instruction));
        assert!(
            lead_in.contains("the language the user writes in this session for headings and text")
        );
        assert!(lead_in.contains("Keep the file's language in partial edits"));
        assert!(lead_in.contains("`- <area>: <path>, <path> → <card>.md` or `→ (no card)`"));
        for name in ["ApplyPatch", "Edit", "Write"] {
            assert_eq!(
                lead_in.contains(name),
                instruction.contains(name),
                "{id}: {name}"
            );
        }
        assert_eq!(t().finish(|| Ok(Vec::new())).unwrap().0.unwrap(), block);
    }
}

#[test]
fn hints_cap_at_three_and_read_or_hinted_cards_stay_quiet_on_resume() {
    let (root, ws) = (tempdir().unwrap(), tempdir().unwrap());
    let p = ws.path();
    for n in ["a", "b", "c", "d", "e"] {
        write(p, &format!("docs/{DIRECTORY}/{n}.md"), card(n, "abcd"));
    }
    let resume = || {
        prepare(root.path(), "s", Some(p), true, true)
            .finish(|| Ok(Vec::new()))
            .unwrap()
            .1
            .unwrap()
    };
    let mut hints = resume();
    let read = json!({"file_path":"app.js"});
    assert!(hints
        .for_result(p, "Read", &json!({"file_path":"uncovered"}), "")
        .is_empty());
    let batch = json!({"files":[{"file_path":p.join("docs/.agents/knowledge/a.md"),"ok":true},{"file_path":"docs/.agents/knowledge/b.md","ok":false}]});
    assert!(hints
        .for_result(p, "Read", &json!({"files":[]}), &batch.to_string())
        .is_empty());
    let first = resume().for_result(p, "Read", &read, "");
    let line = |n| {
        format!("This area has a project knowledge card: docs/.agents/knowledge/{n}.md (read it before exploring further).")
    };
    assert_eq!(first, [line("b"), line("c"), line("d")]);
    assert_eq!(resume().for_result(p, "Read", &read, ""), [line("e")]);
    assert!(resume().for_result(p, "Read", &read, "").is_empty());
}

#[test]
fn codegraph_headers_and_search_result_paths_trigger_hints() {
    let (root, ws) = (tempdir().unwrap(), tempdir().unwrap());
    let p = ws.path();
    write(p, ".agents/knowledge/a.md", card("a", "abcd"));
    for (i, (name, input, out)) in [
        (
            "mcp__codegraph__codegraph_explore",
            json!({}),
            "**`uncovered`**\n**`src/app.rs`** — app",
        ),
        ("Glob", json!({}), r#"{"files":["app.js"]}"#),
        ("Glob", json!({"path":"src/dir.rs"}), r#"{"files":[]}"#),
        ("Grep", json!({}), r#"{"files":["src/app.rs"]}"#),
    ]
    .into_iter()
    .enumerate()
    {
        let mut hints = prepare(root.path(), &i.to_string(), Some(p), true, true)
            .finish(|| Ok(Vec::new()))
            .unwrap()
            .1
            .unwrap();
        assert_eq!(hints.for_result(p, name, &input, out).len(), 1, "{name}");
    }
}
