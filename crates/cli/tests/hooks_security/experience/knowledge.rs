use super::*;

pub(super) fn read_events(protocol: &str, step: usize) -> Vec<Value> {
    let id = format!("read-{step}");
    let args = json!({"file_path":"route.rs"}).to_string();
    if protocol == "openai" {
        vec![
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":"Read","arguments":args}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]
    } else {
        vec![
            json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"fixture","content":[],"usage":{"input_tokens":10,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id,"name":"Read","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":args}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}),
            json!({"type":"message_stop"}),
        ]
    }
}

async fn covered_read(protocol: &'static str, opt_in: bool) {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("project");
    let cards = ws.join(".agents/knowledge");
    std::fs::create_dir_all(&cards).unwrap();
    std::fs::write(ws.join("route.rs"), "covered source marker\n").unwrap();
    let card = |name| {
        std::fs::write(cards.join(format!("{name}.md")), format!("---\nname: {name}\ndescription: route map\npaths: {name}.rs\n---\nprivate card body\n")).unwrap()
    };
    card("route");
    let data = temp.path().join("data");
    let ctx = ServiceContext::open(
        RuntimePaths::new(data.clone()).unwrap(),
        Arc::new(EnvironmentCredentials),
    )
    .unwrap();
    if opt_in {
        deepseek_code_core::project_knowledge::set_enabled(&ctx, true).unwrap();
    }
    let (mock, base, _server) = server(protocol, true).await;
    run(&data, &ws, &base, protocol, None, "first read").await;
    let id = ctx.db.latest_code(&ws).unwrap().unwrap().id;
    card("other");
    run(&data, &ws, &base, protocol, Some(&id), "resumed read").await;
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    if !opt_in {
        for request in requests.iter() {
            let messages = request["messages"].to_string();
            for marker in [
                "# Project knowledge",
                "New knowledge:",
                "This area has a project knowledge card:",
            ] {
                assert!(!messages.contains(marker), "unexpected {marker}");
            }
        }
        assert!(requests[1]["messages"]
            .to_string()
            .contains("covered source marker"));
        return;
    }
    let first = first_user_text(&requests[0]);
    assert_eq!(first.matches("# Project knowledge").count(), 1);
    assert!(first.find("# Experience").unwrap() < first.find("# Project knowledge").unwrap());
    assert!(first.contains("- .agents/knowledge/route.md | route map"));
    let lead = first
        .split_once("# Project knowledge\n")
        .unwrap()
        .1
        .lines()
        .next()
        .unwrap();
    let offered = |name| {
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"].as_str().or(t["function"]["name"].as_str()) == Some(name))
    };
    for name in ["ApplyPatch", "Edit", "Write"] {
        assert_eq!(
            lead.contains(name),
            offered(name) && (name == "ApplyPatch" || !offered("ApplyPatch")),
            "{protocol}: {name}"
        );
    }
    assert!(!first.contains("private card body"));
    assert_eq!(first_user_text(&requests[2]), first);
    assert!(last_user_text(&requests[2])
        .contains("New knowledge:\n- .agents/knowledge/other.md | route map"));
    let hint = "This area has a project knowledge card: .agents/knowledge/route.md (read it before exploring further).";
    for (i, id) in [(1, "read-1"), (3, "read-3")] {
        let messages = requests[i]["messages"].as_array().unwrap();
        let content = if protocol == "openai" {
            &messages
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
                .unwrap()["content"]
        } else {
            &messages
                .iter()
                .filter(|m| m["role"] == "user")
                .flat_map(|m| m["content"].as_array().into_iter().flatten())
                .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
                .unwrap()["content"]
        };
        let result = user_text(&json!({"content":content}));
        assert!(result.contains("covered source marker"), "{result}");
        if i == 1 {
            assert_eq!(result.lines().last(), Some(hint));
        } else {
            assert!(!result.contains("This area has a project knowledge card:"));
        }
    }
}

#[tokio::test]
async fn openai_covered_read_hint_survives_resume() {
    covered_read("openai", true).await;
}

#[tokio::test]
async fn anthropic_covered_read_hint_survives_resume() {
    covered_read("anthropic", true).await;
}

#[tokio::test]
async fn default_config_sends_no_knowledge_block_changes_or_covered_read_hint() {
    covered_read("openai", false).await;
}
