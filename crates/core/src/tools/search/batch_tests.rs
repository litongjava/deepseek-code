use super::*;
use crate::native_engine::tool_loop::model_tool_output;

#[test]
fn schema_and_dispatch_enforce_batch_shape() {
    let dir = tempfile::tempdir().unwrap();
    for def in definitions() {
        let validator = jsonschema::validator_for(&def.input_schema).unwrap();
        let entry = json!({"pattern":"x"});
        for n in [1, 20] {
            assert!(validator.is_valid(&json!({"searches":vec![&entry; n]})));
        }
        for input in [
            json!({"searches":[]}),
            json!({"searches":vec![&entry;21]}),
            json!({"searches":[entry],"pattern":"x"}),
            json!({"searches":[entry],"patterns":["x"]}),
            json!({"searches":[entry],"path":"src"}),
        ] {
            assert!(!validator.is_valid(&input), "{}: {input}", def.name);
            let error = crate::tools::execute_tool(&def.name, input, dir.path().to_str().unwrap())
                .unwrap_err();
            assert!(error.to_string().contains("searches"), "{error}");
        }
        assert!(!validator.is_valid(&json!({"searches":[{"path":"."}]})));
        assert_eq!(
            validator.is_valid(&json!({"searches":[{"patterns":["*.rs"]}]})),
            def.name == "Glob"
        );
    }
}

#[test]
fn single_search_output_goldens() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap();
    std::fs::write(dir.path().join("a.rs"), "first\nmatch\nmatch again\n").unwrap();
    let grep = grep(
        json!({"pattern":"match","output_mode":"content","-B":1,"head_limit":2}),
        cwd,
    )
    .unwrap();
    let text = "a.rs-1-first\na.rs:2:match\n(Showing 2 of 3 entries from offset 0; pass offset=2 to continue.)";
    assert_eq!(
        grep,
        json!({"mode":"content","content":text,"files":["a.rs"],"numFiles":1,"count":3,"truncated":true})
    );
    assert_eq!(model_tool_output("Grep", &grep.to_string()), text);
    for input in [
        json!({"pattern":"*.rs"}),
        json!({"patterns":["*.rs","a.*"]}),
    ] {
        let out = glob(input, cwd).unwrap();
        assert_eq!(
            out,
            json!({"content":"a.rs","files":["a.rs"],"count":1,"truncated":false})
        );
        assert_eq!(model_tool_output("Glob", &out.to_string()), "a.rs");
    }
}

#[test]
fn grep_groups_keep_order_pagination_and_regex_errors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.rs"), "one\ntwo\nthree\n").unwrap();
    let result = grep(
        json!({"searches":[
            {"pattern":".","path":"a.rs","output_mode":"content","head_limit":1,"offset":1},
            {"pattern":"["},{"pattern":"ONE","-i":true,"glob":"*.rs","output_mode":"count"}
        ]}),
        dir.path().to_str().unwrap(),
    )
    .unwrap();
    let text = model_tool_output("Grep", &result.to_string());
    let error = grep(json!({"pattern":"["}), dir.path().to_str().unwrap()).unwrap_err();
    assert!(text.starts_with(&format!("[1] pattern=\".\" path=\"a.rs\"\na.rs:2:two\n(Showing 1 of 3 entries from offset 1; pass offset=2 to continue.)\n\n[2] pattern=\"[\" path=\".\"\nError: {error}")),"{text}");
    assert!(text.ends_with("[3] pattern=\"ONE\" path=\".\"\na.rs:1"));
    assert_eq!(result["files"], json!(["a.rs"]));
}

#[test]
fn glob_groups_walk_separate_roots_and_cap_each() {
    let dir = tempfile::tempdir().unwrap();
    for sub in ["a", "b"] {
        std::fs::create_dir(dir.path().join(sub)).unwrap();
        for n in 0..101 {
            std::fs::write(dir.path().join(sub).join(format!("{n}.rs")), "").unwrap();
        }
    }
    let result = glob(
        json!({"searches":[{"pattern":"*.rs","path":"a"},{"pattern":"*","path":"missing"},
        {"patterns":["*.rs","0.*"],"path":"b"}]}),
        dir.path().to_str().unwrap(),
    )
    .unwrap();
    let text = model_tool_output("Glob", &result.to_string());
    let sections: Vec<_> = text.split("\n\n").collect();
    assert_eq!(sections.len(), 3);
    assert!(sections[0].starts_with("[1] pattern=\"*.rs\" path=\"a\"\n"));
    assert!(sections[1]
        .starts_with("[2] pattern=\"*\" path=\"missing\"\nError: Directory does not exist:"));
    assert!(sections[2].starts_with("[3] patterns=[\"*.rs\",\"0.*\"] path=\"b\"\n"));
    for section in [sections[0], sections[2]] {
        assert_eq!(section.lines().count(), 102);
        assert!(section.contains("100 most recently modified of 101"));
    }
    assert_eq!(result["files"].as_array().unwrap().len(), 200);
}

#[test]
fn shared_budget_names_cut_groups_and_saves_full_pages() {
    let dir = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap();
    let lines = (0..400)
        .map(|n| format!("{n}: {}\n", "測".repeat(40)))
        .collect::<String>();
    std::fs::write(dir.path().join("a"), lines).unwrap();
    let large = json!({"pattern":"測", "output_mode":"content", "head_limit":0});
    let small = json!({"pattern":"missing"});
    let entries = [large.clone(), small, large];
    let result = execute("Grep", json!({"searches":entries}), cwd, Some(data.path())).unwrap();
    let view = model_tool_output("Grep", &result.to_string());
    assert!(view.len() <= crate::performance::MODEL_TOOL_OUTPUT_BYTES);
    assert!(
        view.contains("[Group 1 cut by total output budget]")
            && view.contains("[Group 3 cut by total output budget]")
    );
    assert!(view.contains("[2] pattern=\"missing\" path=\".\"\nNo matches found"));
    let path = view
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Saved tool result (")
        .unwrap()
        .split_once("): ")
        .unwrap()
        .1;
    assert!(Path::new(path).starts_with(data.path().join("cache/tool-outputs")));
    let expected: Vec<_> = entries
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let single = grep(item.clone(), cwd).unwrap();
            format!(
                "[{}] pattern={} path=\".\"\n{}",
                i + 1,
                item["pattern"],
                single["content"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        expected.join("\n\n")
    );
}

#[test]
fn worker_keeps_additional_read_roots() {
    let workspace = tempfile::tempdir().unwrap();
    let extra = tempfile::tempdir().unwrap();
    let file = extra.path().join("file");
    std::fs::write(&file, "found").unwrap();
    let input = json!({"searches":[{"pattern":"missing"},{"pattern":"found","path":file}]});
    let run = || grep(input.clone(), workspace.path().to_str().unwrap()).unwrap();
    assert!(run()["content"].as_str().unwrap().contains("Error:"));
    let result = crate::tools::path_scope::sync_scope_allowed(vec![extra.path().to_owned()], run);
    assert_eq!(
        result["files"],
        json!([super::super::format_path(
            &file,
            super::super::uses_brush_shell()
        )])
    );
}

#[test]
fn invalid_group_options_never_fall_back_to_a_workspace_walk() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["Grep", "Glob"] {
        let result = crate::tools::execute_tool(
            name,
            json!({"searches":[{"pattern":"x","path":123},{"pattern":"x"}]}),
            dir.path().to_str().unwrap(),
        )
        .unwrap();
        let text = result["content"].as_str().unwrap();
        assert_eq!(text.matches("Error: Invalid search:").count(), 1);
        assert!(text.contains("[2] pattern=\"x\" path=\".\"\nNo"));
    }
}
