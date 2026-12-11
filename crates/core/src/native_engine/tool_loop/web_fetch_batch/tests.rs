use super::*;
use crate::native_engine::permission_response::{respond, PermissionResponse};
use crate::permissions::PermissionMode;

const DOC: &str = "https://docs.python.org/";
const HTTP: &str = "http://localhost/a";
const PRIVATE: &str = "https://localhost/private";

#[test]
fn rejects_conflicts_limits_offsets_and_normalized_duplicates() {
    let schema = get_tool_definitions()
        .into_iter()
        .find(|d| d.name == "WebFetch")
        .unwrap()
        .input_schema;
    for bad in [
        json!({"url": DOC,"urls":[HTTP]}),
        json!({"urls":[]}),
        json!({"urls":(0..11).map(|i| format!("https://docs.rs/{i}")).collect::<Vec<_>>()}),
        json!({"urls":[DOC,DOC]}),
        json!({"urls":[HTTP],"offset":0}),
    ] {
        let mut input = bad;
        input["prompt"] = json!("read");
        assert!(
            crate::structured_output::validate_result(&schema, &input.to_string()).is_err(),
            "{input}"
        );
        assert!(single_inputs(&input).is_err());
    }
    assert!(single_inputs(
        &json!({"urls":[DOC,"HTTPS://docs.Python.org:443/#part"],"prompt":"read"})
    )
    .is_err());
}

#[tokio::test]
async fn reviews_in_order_before_any_fetch_and_reuses_project_grant() {
    let root = tempfile::tempdir().unwrap();
    let (engine, mut events, manager) =
        auto_permission_tests::executor(root.path(), "http://127.0.0.1:1");
    let engine = engine.with_permission_host(true);
    manager.set_mode(PermissionMode::AskPermissions);
    let second = "http://localhost/b";
    let input = json!({"urls":[DOC,HTTP,PRIVATE,second],"prompt":"read"});
    assert!(is_http_fetch_input(&input));
    assert!(!engine.is_concurrency_safe("WebFetch", &input));
    assert!(!engine.is_concurrency_safe("WebFetch", &json!({"urls":[DOC, PRIVATE],"prompt":"p"})));
    assert!(engine.is_concurrency_safe("WebFetch", &json!({"urls":[DOC],"prompt":"p"})));
    let log = std::sync::Mutex::new(Vec::new());
    let run = engine.batch_with(&input, "batch", |single, _| {
        let url = single["url"].as_str().unwrap().to_owned();
        log.lock().unwrap().push(format!("fetch {url}"));
        async move { Ok(json!({"result":"answer"})) }
    });
    let host = async {
        for (url, tool, response) in [
            (
                HTTP,
                "WebFetchHttp",
                PermissionResponse::Text("http_project".into()),
            ),
            (
                PRIVATE,
                "WebFetch",
                PermissionResponse::Deny {
                    message: "user declined".into(),
                    interrupt: false,
                },
            ),
        ] {
            let EngineEvent::ToolPermission {
                request_id,
                tool_name,
                input,
                ..
            } = events.recv().await.unwrap()
            else {
                panic!("expected approval")
            };
            assert_eq!(tool_name, tool);
            assert_eq!(input["url"], url);
            log.lock().unwrap().push(format!("answer {url}"));
            respond(&engine.permission_mailbox, &request_id, response)
                .await
                .unwrap();
        }
    };
    let (result, ()) = timeout(Duration::from_secs(10), async { tokio::join!(run, host) })
        .await
        .unwrap();
    let result = result.unwrap();
    assert_eq!(result["result"], format!("URL: {DOC}\nanswer\n\nURL: {HTTP}\nanswer\n\nURL: {PRIVATE}\nDenied: user declined\n\nURL: {second}\nanswer"));
    assert_eq!(
        *log.lock().unwrap(),
        [
            format!("answer {HTTP}"),
            format!("answer {PRIVATE}"),
            format!("fetch {DOC}"),
            format!("fetch {HTTP}"),
            format!("fetch {second}")
        ]
    );
}

#[tokio::test]
async fn modes_error_isolation_and_utf8_budget() {
    let root = tempfile::tempdir().unwrap();
    let (engine, mut events, manager) =
        auto_permission_tests::executor(root.path(), "http://127.0.0.1:1");
    let engine = engine.with_permission_host(false);
    for mode in [
        PermissionMode::DontAsk,
        PermissionMode::BypassPermissions,
        PermissionMode::PlanMode,
        PermissionMode::Auto,
    ] {
        manager.set_mode(mode);
        let input = json!({"urls":[DOC,HTTP,PRIVATE],"prompt":"p"});
        let out = engine
            .batch_with(&input, "batch", |single, _| async move {
                if single["url"] == PRIVATE {
                    anyhow::bail!("fixture TLS failure");
                }
                assert_eq!(single["url"], DOC);
                Ok(json!({"result":"界".repeat(16000)}))
            })
            .await
            .unwrap();
        let text = out["result"].as_str().unwrap();
        assert!(text.len() <= crate::performance::MODEL_TOOL_OUTPUT_BYTES);
        assert!(text.contains("[cut to this URL's output budget]"));
        assert!(text.contains(&format!("URL: {HTTP}\nDenied:")));
        let status = if mode == PermissionMode::BypassPermissions {
            "Error: fixture TLS failure"
        } else {
            "Denied:"
        };
        assert!(
            text.contains(&format!("URL: {PRIVATE}\n{status}")),
            "{mode:?}"
        );
        assert!(events.try_recv().is_err());
    }
}
