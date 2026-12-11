use super::*;
use serde_json::json;

// Each group shares a stored-result contract. Extend this list only when the
// producer's own failure is fully represented by the stored flag.
const FLAG_ONLY: &[(&[&str], &str)] = &[
    (
        &["Read", "Write", "NotebookEdit"],
        "File contents and edit receipts are data; the call records its failure separately.",
    ),
    (
        &["Glob", "Grep", "ListDir", "ContextSearch", "LSP", "lsp"],
        "Matches, entries and workspace diagnostics describe the query target.",
    ),
    (
        &[
            "WebFetch",
            "WebSearch",
            "ReadMcpResource",
            "ListMcpResources",
            "mcp__*",
        ],
        "Fetched content, resource listings and remote result bodies are opaque.",
    ),
    (
        &["Browser"],
        "The adapter returns failed dsb commands as errors; successful page text is opaque.",
    ),
    (
        &["MySQL", "Postgres", "SQLite"],
        "Rows and profile receipts are data; a failed client or statement is returned as an error.",
    ),
    (
        &["PluginRun", "Skill", "Config", "McpInstall", "SyntheticOutput", "brief"],
        "Extension output, instructions, configuration and transformed text are payloads.",
    ),
    (
        &["ReportFindings", "ProposeGoal", "CompactContext"],
        "A report or proposal receipt does not confirm execution of its subject.",
    ),
    (
        &[
            "CronCreate",
            "CronDelete",
            "CronList",
            "ScheduleWakeup",
            "cron",
        ],
        "Scheduling receipts describe future triggers, not an executing job.",
    ),
    (
        &["Restart"],
        "The receipt queues a host relaunch after the turn; nothing runs in the background.",
    ),
    (
        &[
            "EnterWorktree",
            "ExitWorktree",
            "worktree",
            "EnterPlanMode",
            "ExitPlanMode",
        ],
        "Workspace and mode transitions have no background execution outcome.",
    ),
    (
        &["ListAgents", "SendMessage", "TeamCreate", "team"],
        "Session directories, mailbox receipts and coordination documents describe other objects.",
    ),
    (
        &["ImNotify"],
        "The receipt says a chat message was handed to its channel, not what anyone did with it.",
    ),
    (
        &["OcrImage"],
        "Recognized text is quoted from an image; failures set the error flag.",
    ),
    (
        &["ImageGenerate"],
        "The success receipt describes a saved image; generation failures are stored separately.",
    ),
    (
        &["DeepSeekCode", "ClaudeCode", "Codex"],
        "The adapter checks the child process before returning its answer and session ID.",
    ),
    (
        &[
            "CrpCreate",
            "CrpList",
            "CrpShow",
            "CrpSend",
            "CrpUpdateSpec",
            "CrpAnswer",
            "CrpSubmit",
            "CrpProposeTask",
        ],
        "CRP records refer to a separate supervised task and approval lifecycle.",
    ),
    (
        &[
            "SessionMetadata",
            "SessionMessages",
            "SessionEvents",
            "SessionChildren",
            "ArtifactRead",
        ],
        "Session evidence and artifact contents can quote arbitrary outcomes.",
    ),
];

#[tokio::test]
async fn every_dispatched_tool_has_an_outcome_decision() {
    use crate::super_agent::{crp, MemberRole, Role};
    let mut defs = crate::native_engine::tool_loop::builtin_tool_catalog();
    for (role, member) in [
        (Role::Router, None),
        (Role::Agent, Some(MemberRole::Coder)),
        (Role::Agent, Some(MemberRole::Reviewer)),
    ] {
        defs.extend(crp::definitions(role, member));
    }
    use crate::super_agent::tester::{schema, TesterTurn};
    defs.extend(schema::definitions(&TesterTurn::Author));
    defs.extend(schema::definitions(&TesterTurn::RunSubmission {
        plan_id: "fixture".into(),
        patch_id: "patch".into(),
    }));
    let root = tempfile::tempdir().unwrap();
    let registry = crate::mcp::McpToolRegistry::new(std::sync::Arc::new(
        crate::mcp::McpServerManager::new(root.path().join("mcp.json")),
    ));
    let mcp = registry.get_all_tools().await.unwrap();
    let mut names: std::collections::BTreeSet<_> = defs
        .into_iter()
        .map(|def| def.name)
        .chain(mcp.into_iter().map(|def| def.name))
        .collect();
    names.extend(crate::tools::external_agents::registered_names().map(str::to_owned));
    names.extend(
        crate::permissions::patterns::TOOL_ALIASES
            .iter()
            .map(|(alias, _)| alias.to_string()),
    );
    // Dispatch-only legacy names, stored shell/output spellings and the open
    // namespace owned by configured MCP servers are absent from model catalogs.
    names.extend(
        [
            "cron",
            "worktree",
            "lsp",
            "PowerShell",
            "AgentOutput",
            "BashOutput",
            "mcp__*",
        ]
        .map(str::to_owned),
    );
    let mut missing = Vec::new();
    for name in names {
        let decisions = usize::from(contract(&name).is_some())
            + FLAG_ONLY
                .iter()
                .filter(|(group, reason)| group.contains(&name.as_str()) && !reason.is_empty())
                .count();
        if decisions != 1 {
            missing.push((name, decisions));
        }
    }
    assert!(
        missing.is_empty(),
        "missing or conflicting outcome decisions: {missing:?}"
    );
}

#[test]
fn outcome_fields_belong_to_their_producers() {
    let fields = json!({"status":"failed","exit_code":17,"success":false,"is_error":true});
    let read = |name, flag, fields: &Value| tool_outcome(name, flag, fields, &Value::Null);
    for name in [
        "Read",
        "TodoRead",
        "TaskList",
        "mcp__tracker__get_issue",
        "CustomLookup",
    ] {
        assert_eq!(read(name, false, &fields), ToolOutcome::default());
        let failed = read(name, true, &fields);
        assert!(failed.failed && failed.exit_code.is_none());
        assert_eq!(read(name, false, &json!({"status":"running"})), ToolOutcome::default());
    }
    for name in [
        "Bash",
        "Python",
        "PowerShell",
        "Monitor",
        "TaskGet",
        "TaskOutput",
        "AgentOutputTool",
        "BashOutputTool",
        "AgentOutput",
        "BashOutput",
        "GitHub",
    ] {
        let result = read(name, false, &fields);
        assert!(result.failed);
        assert_eq!(result.exit_code, Some(17));
    }
    for name in ["Edit", "MultiEdit"] {
        assert!(read(name, false, &json!({"success":false,"replacements":0})).failed);
        assert!(!read(name, false, &json!({"success":true})).failed);
    }
    for name in ["TaskCreate", "TaskUpdate", "TaskStop", "KillShell"] {
        let result = read(name, false, &fields);
        assert!(result.failed && result.exit_code.is_none());
        assert!(read(name, false, &json!({"status":"running"})).unfinished());
    }
}

#[test]
fn only_confirmed_terminal_records_resolve_pending_handles() {
    let read = |name, fields: Value| tool_outcome(name, false, &fields, &Value::Null);
    for (name, key, kind) in [
        ("Task", "agent_id", HandleKind::Agent),
        ("Workflow", "task_id", HandleKind::Task),
        ("ToolScript", "task_id", HandleKind::Task),
        ("Bash", "task_id", HandleKind::Task),
    ] {
        let result = read(name, json!({key:"work","status":"running"}));
        let handle = result.pending.unwrap();
        assert_eq!((handle.kind, handle.id.as_str()), (kind, "work"));
    }
    let ack = read(
        "KillShell",
        json!({"task_id":"work","cancellation_requested":true,"status":"running"}),
    );
    assert!(ack.unfinished() && ack.terminal_for.is_none());
    let unconfirmed = read(
        "TaskStop",
        json!({"record_cancelled":false,"task":{"id":"work","status":"cancelled"}}),
    );
    assert!(unconfirmed.terminal_for.is_none());
    let confirmed = read(
        "TaskStop",
        json!({"record_cancelled":true,"task":{"id":"work","status":"cancelled"}}),
    );
    assert!(!confirmed.failed);
    assert_eq!(confirmed.terminal_for.unwrap().1, TerminalState::Cancelled);
    for (status, termination, expected) in [
        ("interrupted", "owner_lost", TerminalState::OwnerLost),
        ("interrupted", "shutdown", TerminalState::Interrupted),
        ("failed", "error", TerminalState::Failed),
        ("completed", "success", TerminalState::Completed),
    ] {
        let result = read(
            "TaskGet",
            json!({"task_id":"work","status":status,"termination":termination,"retrieval_status":"success"}),
        );
        assert_eq!(result.failed, expected != TerminalState::Completed);
        let (handle, terminal) = result.terminal_for.unwrap();
        assert_eq!((handle.id.as_str(), terminal), ("work", expected));
    }
}
