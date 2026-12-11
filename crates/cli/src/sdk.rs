//! SDK control messages share the active engine; stdin remains live during turns.
use crate::{
    args::Cli,
    sdk_input::{Frame, UserMessage, UserSource},
    session::Session,
};
use anyhow::{bail, ensure, Context, Result};
use deepseek_code_core::native_engine::permission_response::PermissionResponse;
use deepseek_code_core::services::input_queue::{self, QueueMode, QueueState};
use serde_json::{json, Value};
enum Reply {
    Question(Option<String>),
    Permission(PermissionResponse),
}
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::{oneshot, Mutex};
#[path = "sdk_permission_updates.rs"]
mod permission_updates;

enum RequestKind {
    Tool,
    Question(String),
    WebFetchHttp,
}

const HTTP_SCOPES: [&str; 4] = ["http_once", "http_session", "http_project", "http_user"];

#[derive(Default)]
pub struct Permissions {
    pending: Mutex<HashMap<String, (Value, RequestKind, oneshot::Sender<Result<Reply>>)>>,
    cancelled: Mutex<VecDeque<String>>,
    closed: AtomicBool,
    updates: Option<Arc<permission_updates::Updates>>,
}
impl Permissions {
    pub async fn ask(
        &self,
        id: &str,
        tool_use_id: &str,
        tool: &str,
        input: &Value,
    ) -> Result<PermissionResponse> {
        match self
            .request(id, tool_use_id, tool, input, None, None)
            .await?
        {
            Reply::Permission(response) => Ok(response),
            Reply::Question(_) => bail!("Question answer cannot approve a tool"),
        }
    }

    pub async fn ask_question(
        &self,
        id: &str,
        tool_use_id: &str,
        question: &str,
        original: &Value,
    ) -> Result<Option<String>> {
        ensure!(
            original["question"] == question,
            "Active question does not match its tool input"
        );
        let options = original["options"]
            .as_array()
            .context("Question options must be an array")?;
        ensure!(
            original.get("multiSelect").is_none_or(Value::is_boolean),
            "Question multiSelect must be a boolean"
        );
        let options = options
            .iter()
            .map(|option| -> Result<Value> {
                ensure!(
                    option["label"]
                        .as_str()
                        .is_some_and(|label| !label.trim().is_empty()),
                    "Question option needs a nonempty label"
                );
                let mut option = option.clone();
                if option.get("description").is_none() {
                    option["description"] = json!("");
                }
                ensure!(
                    option["description"].is_string(),
                    "Question option description must be text"
                );
                Ok(option)
            })
            .collect::<Result<Vec<_>>>()?;
        let input = json!({"questions":[{"question":question,"header":"Question","options":options,"multiSelect":original.get("multiSelect").cloned().unwrap_or(json!(false))}]});
        match self
            .request(
                id,
                tool_use_id,
                "AskUserQuestion",
                &input,
                Some(question.to_owned()),
                original["description"].as_str(),
            )
            .await?
        {
            Reply::Question(answer) => Ok(answer),
            Reply::Permission(_) => bail!("Tool decision cannot answer a question"),
        }
    }

    async fn request(
        &self,
        id: &str,
        tool_use_id: &str,
        tool: &str,
        input: &Value,
        question: Option<String>,
        description: Option<&str>,
    ) -> Result<Reply> {
        let mut pending = self.pending.lock().await;
        ensure!(
            !self.closed.load(Ordering::SeqCst),
            "SDK input closed before tool approval"
        );
        let (tx, rx) = oneshot::channel();
        let kind = match question {
            Some(question) => RequestKind::Question(question),
            None if tool == "WebFetchHttp" => RequestKind::WebFetchHttp,
            None => RequestKind::Tool,
        };
        pending.insert(id.into(), (input.clone(), kind, tx));
        let mut frame = json!({"type":"control_request","request_id":id,"request":{"subtype":"can_use_tool","tool_name":tool,"input":input,"tool_use_id":tool_use_id}});
        if let Some(origin) =
            deepseek_code_core::native_engine::permission_response::toolscript_origin(id)
        {
            frame["request"]["toolscript"] = serde_json::to_value(&origin)?;
            frame["request"]["description"] = json!(format!(
                "From ToolScript (parent {})",
                origin.parent_tool_use_id
            ));
        }
        if tool == "WebFetchHttp" {
            frame["request"]["httpScopes"] = json!(HTTP_SCOPES);
        }
        if let Some(description) = description {
            frame["request"]["description"] = json!(description);
        }
        crate::session::emit_json(&frame)?;
        drop(pending);
        rx.await.context("SDK permission channel closed")?
    }
    async fn remember_cancelled(&self, id: &str) {
        let mut cancelled = self.cancelled.lock().await;
        cancelled.push_back(id.into());
        while cancelled.len() > 256 {
            cancelled.pop_front();
        }
    }
    pub async fn cancel_one(&self, id: &str) {
        let mut pending = self.pending.lock().await;
        if let Some((_, _, tx)) = pending.remove(id) {
            self.remember_cancelled(id).await;
            let _ = tx.send(Err(anyhow::anyhow!(
                "SDK permission resolved by another source"
            )));
            let _ = crate::session::emit_json(
                &json!({"type":"control_cancel_request","request_id":id}),
            );
        }
    }
    pub async fn cancel(&self) {
        for (id, (_, _, tx)) in self.pending.lock().await.drain() {
            self.remember_cancelled(&id).await;
            // Keep the common cancellation prefix when Session adds context.
            let _ = tx.send(Err(anyhow::anyhow!("Interrupted by SDK host")));
            let _ = crate::session::emit_json(
                &json!({"type":"control_cancel_request","request_id":id}),
            );
        }
    }
    async fn respond(&self, value: &Value) -> Result<()> {
        let response = &value["response"];
        let id = response["request_id"]
            .as_str()
            .context("Missing response request_id")?;
        let Some((input, kind, tx)) = self.pending.lock().await.remove(id) else {
            // The host may have sent its answer before receiving our cancel
            // frame. Its prepared policy patch must be discarded, not treated
            // as a fatal protocol error that interrupts the winning tool.
            if self
                .cancelled
                .lock()
                .await
                .iter()
                .any(|cancelled| cancelled == id)
            {
                return Ok(());
            }
            bail!("Unknown or completed SDK permission request: {id}")
        };
        let answer = (|| -> Result<Reply> {
            ensure!(
                response["subtype"] == "success",
                "SDK host rejected permission request: {}",
                response["error"]
            );
            let result = &response["response"];
            match result["behavior"].as_str() {
                Some("allow") => {
                    if matches!(kind, RequestKind::WebFetchHttp) {
                        let scope = result["httpScope"]
                            .as_str()
                            .filter(|s| HTTP_SCOPES.contains(s));
                        let unchanged = result.get("updatedInput").is_none_or(|v| v == &input);
                        return Ok(Reply::Permission(match scope {
                            Some(scope) if unchanged && result.get("updatedPermissions").is_none() => {
                                PermissionResponse::Text(scope.to_owned())
                            }
                            _ => PermissionResponse::Deny {
                                message: "HTTP approval requires an explicit httpScope and cannot update input or permissions".into(),
                                interrupt: false,
                            },
                        }));
                    }
                    if let RequestKind::Question(question) = &kind {
                        let answer = question_answer(&input, question, &result["updatedInput"])?;
                        if let Some(updates) = result.get("updatedPermissions") {
                            self.updates
                                .as_ref()
                                .context("SDK session permission updates unavailable")?
                                .apply(updates)?;
                        }
                        Ok(Reply::Question(Some(answer)))
                    } else {
                        let updated_input = result
                            .get("updatedInput")
                            .map(|value| {
                                ensure!(value.is_object(), "SDK updatedInput must be an object");
                                Ok(value.clone())
                            })
                            .transpose()?;
                        let commit = result
                            .get("updatedPermissions")
                            .map(|value| {
                                self.updates
                                    .as_ref()
                                    .context("SDK session permission updates unavailable")?
                                    .prepare(value)
                            })
                            .transpose()?;
                        Ok(Reply::Permission(PermissionResponse::Allow {
                            updated_input,
                            commit,
                            note: None,
                        }))
                    }
                }
                Some("deny") => {
                    let message = result
                        .get("message")
                        .map(|value| value.as_str().context("SDK denial message must be text"))
                        .transpose()?
                        .unwrap_or("SDK host denied the operation")
                        .to_owned();
                    let interrupt = result
                        .get("interrupt")
                        .map(|value| {
                            value
                                .as_bool()
                                .context("SDK denial interrupt must be boolean")
                        })
                        .transpose()?
                        .unwrap_or(false);
                    if matches!(kind, RequestKind::Question(_)) {
                        ensure!(!interrupt, "Interrupted by SDK host: {message}");
                        return Ok(Reply::Question(None));
                    }
                    Ok(Reply::Permission(PermissionResponse::Deny {
                        message,
                        interrupt,
                    }))
                }
                _ => bail!("SDK permission response needs behavior allow or deny"),
            }
        })();
        let _ = tx.send(answer);
        Ok(())
    }
}

fn question_answer(input: &Value, question: &str, updated: &Value) -> Result<String> {
    let mut fields = updated
        .as_object()
        .context("AskUserQuestion approval needs updatedInput with answers")?
        .clone();
    let answers = fields
        .remove("answers")
        .context("AskUserQuestion approval needs answers")?;
    ensure!(
        Value::Object(fields) == *input,
        "AskUserQuestion updatedInput may add answers but cannot change questions or options"
    );
    let answers = answers
        .as_object()
        .context("AskUserQuestion answers must map question text to answer strings")?;
    ensure!(
        answers.len() == 1,
        "SDK must answer exactly the requested question"
    );
    let answer = answers
        .get(question)
        .and_then(Value::as_str)
        .context("SDK answer does not match the requested question")?;
    ensure!(
        !answer.trim().is_empty() && answer.len() <= 64 * 1024,
        "SDK answer must be nonempty and at most 64 KiB"
    );
    Ok(answer.to_owned())
}

#[cfg(test)]
mod question_tests {
    use super::*;
    #[tokio::test]
    async fn approval_patch_is_deferred_until_effective_input_is_validated() {
        use deepseek_code_core::permissions::{
            AuditLogger, PermissionContext, PermissionManager, PermissionMode, PermissionResult,
        };
        let manager = Arc::new(PermissionManager::new(Arc::new(AuditLogger::new(16))));
        manager.set_mode(PermissionMode::AskPermissions);
        let updates = Arc::new(permission_updates::Updates::new(
            manager.clone(),
            "one".into(),
        ));
        let permissions = Permissions {
            updates: Some(updates),
            ..Permissions::default()
        };
        let (tx, rx) = oneshot::channel();
        permissions.pending.lock().await.insert(
            "request".into(),
            (json!({"path":"first"}), RequestKind::Tool, tx),
        );
        permissions.respond(&json!({"response":{"subtype":"success","request_id":"request","response":{"behavior":"allow","updatedInput":{"path":"second"},"updatedPermissions":[{"type":"addRules","destination":"session","behavior":"allow","rules":[{"toolName":"Write"}]}]}}})).await.unwrap();
        assert!(matches!(
            rx.await.unwrap(),
            Ok(Reply::Permission(PermissionResponse::Allow { .. }))
        ));
        let context = PermissionContext {
            mcp_read_only: false,
            tool_name: "Write".into(),
            tool_input: json!({"path":"first"}),
            conversation_id: "one".into(),
            user_id: None,
            workspace_path: None,
        };
        assert!(matches!(
            manager.check_permission(&context),
            PermissionResult::RequiresConfirmation(_)
        ));
    }
    #[tokio::test]
    async fn webfetch_http_requires_explicit_scope_without_policy_or_target_changes() {
        let permissions = Permissions::default();
        let input = json!({"origin":"http://example.org", "local":false});
        for (result, expected) in HTTP_SCOPES
            .iter()
            .map(|scope| {
                (
                    json!({"behavior":"allow", "httpScope":scope, "updatedInput":input}),
                    Some(*scope),
                )
            })
            .chain([
                (json!({"behavior":"deny", "httpScope":"http_user"}), None),
                (json!({"behavior":"allow"}), None),
                (json!({"behavior":"allow", "httpScope":"always"}), None),
                (
                    json!({"behavior":"allow", "httpScope":"http_user", "updatedInput":{}}),
                    None,
                ),
                (
                    json!({"behavior":"allow", "httpScope":"http_user", "updatedPermissions":[]}),
                    None,
                ),
            ])
        {
            let (tx, rx) = oneshot::channel();
            permissions
                .pending
                .lock()
                .await
                .insert("id".into(), (input.clone(), RequestKind::WebFetchHttp, tx));
            permissions.respond(&json!({"response":{"subtype":"success", "request_id":"id", "response":result}})).await.unwrap();
            match (rx.await.unwrap().unwrap(), expected) {
                (Reply::Permission(PermissionResponse::Text(actual)), Some(want)) => {
                    assert_eq!(actual, want)
                }
                (Reply::Permission(PermissionResponse::Deny { .. }), None) => (),
                _ => panic!("unexpected decision for {result}"),
            }
        }
    }

    #[test]
    fn answer_requires_exact_question_and_unchanged_input() {
        let input =
            json!({"questions":[{"question":"Language?","multiSelect":false,"options":[]}]});
        let mut updated = input.clone();
        updated["answers"] = json!({"Language?":"自定义 Rust"});
        assert_eq!(
            question_answer(&input, "Language?", &updated).unwrap(),
            "自定义 Rust"
        );
        for answers in [
            json!({}),
            json!({"Other":"Rust"}),
            json!({"Language?":3}),
            json!({"Language?":""}),
            json!({"Language?":"Rust","Other":"Go"}),
        ] {
            updated["answers"] = answers;
            assert!(question_answer(&input, "Language?", &updated).is_err());
        }
        updated["answers"] = json!({"Language?":"Rust"});
        updated["questions"][0]["multiSelect"] = json!(true);
        assert!(question_answer(&input, "Language?", &updated).is_err());
    }
}
/// Reference permission mode names mapped onto this CLI's mode names.
pub(crate) fn internal_mode(mode: &str) -> &str {
    match mode {
        "default" => "ask",
        "acceptEdits" => "accept-edits",
        "bypassPermissions" => "bypass",
        "dontAsk" => "dont-ask",
        other => other,
    }
}

async fn set_permission_mode(session: &Session, request: &Value) -> Result<Value> {
    let mode = internal_mode(request["mode"].as_str().context("mode is required")?);
    ensure!(
        request.get("ultraplan").is_none_or(|v| v == false),
        "ultraplan is not supported"
    );
    session.set_permission_mode(mode).await?;
    Ok(json!({}))
}

/// Drops a queued user message by uuid; one already running is not affected.
fn cancel_queued(queue: &mut VecDeque<UserMessage>, request: &Value) -> Result<Value> {
    let uuid = request["message_uuid"]
        .as_str()
        .context("message_uuid is required")?;
    let before = queue.len();
    queue.retain(|message| message.uuid.as_deref() != Some(uuid));
    Ok(json!({"cancelled":queue.len() != before}))
}

fn response(id: &Value, result: Result<Value>) -> Result<()> {
    crate::session::emit_json(&match result {
        Ok(value) => {
            json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":value}})
        }
        Err(error) => {
            json!({"type":"control_response","response":{"subtype":"error","request_id":id,"error":format!("{error:#}")}})
        }
    })
}
async fn idle_control(
    cli: &Cli,
    initialization: &mut crate::sdk_initialization::State,
    session: &mut Session,
    frame: &Value,
) -> Result<()> {
    let request = &frame["request"];
    if let Some(result) = crate::sdk_queries::read_only(session, request).await {
        return response(&frame["request_id"], result);
    }
    if let Some(result) = crate::sdk_operations::handle(session, request).await {
        return response(&frame["request_id"], result);
    }
    let result = async {
        match request["subtype"].as_str().unwrap_or("") {
            "initialize" => initialization.initialize(cli, session, request).await,
            "interrupt" => Ok(json!({})),
            "set_permission_mode" => set_permission_mode(session, request).await,
            "set_max_thinking_tokens" => {
                let effort = crate::sdk_queries::thinking_effort(request)?;
                crate::session_commands::set_effort(session, effort)?;
                Ok(json!({}))
            }
            "apply_flag_settings" => crate::sdk_queries::apply_flag_settings(session, request).await,
            // Idle means nothing is queued, so there is nothing to drop.
            "cancel_async_message" => cancel_queued(&mut VecDeque::new(), request),
            "set_model" => {
                let model = request["model"]
                    .as_str()
                    .context("An explicit configured model is required")?;
                session.sdk_set_model(model).await?;
                Ok(json!({}))
            }
            other => bail!("Unsupported SDK control request: {other}"),
        }
    }
    .await;
    response(&frame["request_id"], result)
}
/// A stream-json frame steered into the running turn: its durable queue entry
/// and the original frame, restored if the turn ends before a boundary.
struct SteeredFrame {
    item_id: i64,
    message: UserMessage,
}

/// Plain prompts follow the REPL rule; commands and frames for another session
/// keep their previous next-turn behavior.
fn steers_mid_turn(message: &UserMessage, session: &str) -> bool {
    message.source != UserSource::SessionStartHook
        && crate::session::queues_mid_turn(&message.text)
        && message
            .session_id
            .as_deref()
            .is_none_or(|id| id.is_empty() || id == "default" || id == session)
}

/// Cancel the durable entries a host cancellation names, unless the engine
/// already handed them to the running turn.
fn cancel_steered(
    db: &impl deepseek_code_core::db::session_store::SessionAccess,
    session: &str,
    steered: &mut Vec<SteeredFrame>,
    request: &Value,
) -> bool {
    let Some(uuid) = request["message_uuid"].as_str() else {
        return false;
    };
    let items = input_queue::list(db, session).unwrap_or_default();
    let mut cancelled = false;
    steered.retain(|frame| {
        if frame.message.uuid.as_deref() != Some(uuid) {
            return true;
        }
        let Some(item) = items.iter().find(|item| item.id == frame.item_id) else {
            return true;
        };
        if item.state != QueueState::Queued {
            // Handed off or claimed: the running turn owns it now.
            return true;
        }
        match input_queue::remove(db, session, item.id, item.revision) {
            Ok(_) => {
                cancelled = true;
                false
            }
            Err(_) => true,
        }
    });
    cancelled
}

/// Discard frames the host can no longer continue: the turn is aborted and no
/// later turn may inherit them.
fn discard_steered(
    db: &impl deepseek_code_core::db::session_store::SessionAccess,
    session: &str,
    steered: &mut Vec<SteeredFrame>,
) {
    if steered.is_empty() {
        return;
    }
    let ids: Vec<i64> = steered.iter().map(|frame| frame.item_id).collect();
    if let Err(error) = input_queue::cancel_undelivered(db, session, &ids) {
        eprintln!("Could not discard steered messages: {error:#}");
    }
    steered.clear();
}

/// Delivered items keep their transcript row; leftovers become the next turn.
/// Returns the (uuid, handoff message id) pairs the host can address later.
fn reconcile_steered(
    db: &impl deepseek_code_core::db::session_store::SessionAccess,
    session: &str,
    steered: &mut Vec<SteeredFrame>,
    queue: &mut VecDeque<UserMessage>,
) -> Result<Vec<(String, String)>> {
    if steered.is_empty() {
        return Ok(Vec::new());
    }
    let states: HashMap<i64, _> = input_queue::list(db, session)?
        .into_iter()
        .map(|item| (item.id, item))
        .collect();
    let mut delivered = Vec::new();
    let mut undelivered = Vec::new();
    for frame in steered.drain(..) {
        match states.get(&frame.item_id).map(|item|item.state) {
            Some(QueueState::Handoff) => {
                if let (Some(uuid), Some(effect)) = (frame.message.uuid.clone(), states[&frame.item_id].handoff_id.clone()) {
                    delivered.push((uuid, effect));
                }
            }
            Some(QueueState::Queued | QueueState::Claimed) => undelivered.push(frame),
            // Cancelled by the host or another reader: the frame is gone.
            Some(QueueState::Cancelled) | None => {}
        }
    }
    if !undelivered.is_empty() {
        let ids: Vec<i64> = undelivered.iter().map(|frame| frame.item_id).collect();
        let cancelled: std::collections::HashSet<i64> =
            input_queue::cancel_undelivered(db, session, &ids)?
                .into_iter()
                .map(|item| item.id)
                .collect();
        // Restored frames were meant for the turn that just ended, so they run
        // before frames that were never eligible for steering.
        for frame in undelivered.into_iter().rev() {
            if cancelled.contains(&frame.item_id) {
                queue.push_front(frame.message);
            }
        }
    }
    Ok(delivered)
}

pub async fn run(
    cli: &Cli,
    session: &mut Session,
    initial: Option<&str>,
    source: &str,
) -> Result<()> {
    let runtime = crate::sdk_hooks::Runtime::default();
    // Declared before run_inner: dropping run first closes its event receiver,
    // then this guard revokes callbacks. The engine prioritizes receiver closure.
    let cleanup = runtime.cleanup();
    session.sdk_hooks = Some(runtime);
    session.sdk_mcp.clear();
    let transport = Arc::new(crate::sdk_mcp::Transport::default());
    let mcp_cleanup = crate::sdk_mcp::Cleanup { runtime:session.sdk_mcp.clone(), transport:transport.clone() };
    session.sdk_mcp_transport = Some(transport);
    let result = Box::pin(run_inner(cli, session, initial, source)).await;
    if result.is_err() {
        session.engine.cancel_turn(&session.id).await;
    }
    if let Some(runtime) = &session.sdk_hooks {
        runtime.broker.close();
    }
    drop(mcp_cleanup);
    session.sdk_mcp_transport.take();
    session
        .end_hooks(if result.is_ok() {
            "prompt_input_exit"
        } else {
            "other"
        })
        .await;
    session.sdk_hooks.take();
    drop(cleanup);
    if let Some(permissions) = session.sdk_permissions.take() {
        permissions.closed.store(true, Ordering::SeqCst);
        permissions.cancel().await;
    }
    session.sdk_content = None;
    session.sdk_interrupt = None;
    session.sdk_overrides = Default::default();
    session.engine.clear_runtime_agents(&session.id);
    result
}

async fn run_inner(
    cli: &Cli,
    session: &mut Session,
    initial: Option<&str>,
    source: &str,
) -> Result<()> {
    let callbacks = session
        .sdk_hooks
        .as_ref()
        .context("SDK callback runtime unavailable")?
        .broker
        .clone();
    let mcp = session.sdk_mcp_transport.as_ref().context("SDK MCP transport unavailable")?.broker.clone();
    let updates = Arc::new(
        permission_updates::Updates::new(session.permissions.clone(), session.id.clone())
            .with_settings(permission_updates::SettingsScope {
                data_dir: session.paths.data_dir.clone(),
                workspace: session.workspace.clone(),
                project_trusted: true,
            }),
    );
    let _cleanup = permission_updates::Cleanup(updates.clone());
    let permissions = Arc::new(Permissions {
        updates: Some(updates),
        ..Permissions::default()
    });
    session.sdk_permissions = Some(permissions.clone());
    session.sdk_overrides = Default::default();
    session.engine.clear_runtime_agents(&session.id);
    let mut initialization = crate::sdk_initialization::State::default();
    let mut frames = crate::sdk_input::stdin();
    let mut queue = VecDeque::<UserMessage>::new();
    if let Some(text) = initial {
        let mut message = crate::sdk_input::parse_line(
            &json!({"type":"user","message":{"role":"user","content":text}}).to_string(),
        )?;
        message.source = UserSource::CommandLine;
        message.action = Default::default();
        queue.push_back(message);
    }
    let mut eof = false;
    let mut failed = false;
    let mut started = false;
    // A failed turn stops automatic background wake-ups, as for any other turn.
    let mut background_wake = true;
    let mut answered = Vec::<(String, String)>::new();
    let mut suggestions = tokio::task::JoinSet::new();
    // Captures the count before the first poll, so a signal received while a
    // frame, a turn or a control reply is being handled still ends the input
    // loop instead of becoming the next wait's baseline.
    let mut signal_scope = crate::signals::interrupt_scope();
    deepseek_code_core::foreground::check()?;
    loop {
        for (uuid, id) in std::mem::take(&mut answered) {
            session.sdk_overrides.message_ids.insert(uuid, id);
        }
        if !started && (initialization.is_initialized() || !queue.is_empty()) {
            initialization.start_user_turn();
            let requires_host = session
                .sdk_hooks
                .as_ref()
                .is_some_and(|runtime| runtime.has_callbacks()) || !session.sdk_mcp.names().is_empty();
            pump_lifecycle(
                Box::pin(session.start_hooks(source)),
                &callbacks,
                &mcp,
                &permissions,
                &mut frames,
                &mut queue,
                &mut eof,
                requires_host,
                None,
            )
            .await?;
            if let Some(text) = session.initial_hook_message.take() {
                let mut message = crate::sdk_input::parse_line(
                    &json!({"type":"user","message":{"role":"user","content":text}}).to_string(),
                )?;
                message.source = UserSource::SessionStartHook;
                message.action = Default::default();
                message.envelope["origin"] = json!({"type":"hook","hookEvent":"SessionStart"});
                queue.push_front(message);
            }
            if source == "resume"
                && session.sdk_overrides.prompt_suggestions
                && crate::prompt_suggestion::enabled(&session.paths.data_dir)
            {
                if let Some(ghost) = crate::prompt_suggestion::Ghost::load(session) {
                    emit_prompt_suggestion(session, &ghost.saved.text)?;
                }
            }
            started = true;
        }
        if let Some(mut message) = queue.pop_front() {
            // Dropping the prior set aborts in-flight work and discards any
            // queued result before this user message can start a new turn.
            suggestions = tokio::task::JoinSet::new();
            initialization.start_user_turn();
            // Reference SDKs label messages "default" before they learn the session id.
            ensure!(
                message
                    .session_id
                    .as_deref()
                    .is_none_or(|id| id.is_empty() || id == "default" || id == session.id),
                "Input session_id differs from active session"
            );
            if let Err(error) = crate::worker_frontend::Shutdown::dispatch(message.action) {
                if matches!(message.action, crate::worker_frontend::ActionOrigin::Automatic(_)) { continue; }
                crate::session::emit_json(&crate::sdk_messages::error_result(
                    &session.id,
                    &error.to_string(),
                ))?;
                failed = true;
                background_wake = false;
                continue;
            }
            // Every accepted message gets a UUID so hosts can address it later.
            let message_uuid = message.uuid.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            if cli.replay_user_messages {
                let mut envelope = std::mem::take(&mut message.envelope);
                envelope["session_id"] = json!(session.id);
                envelope["uuid"] = json!(message_uuid);
                crate::session::emit_json(&envelope)?;
            }
            let mut image_content = message
                .content
                .as_array()
                .filter(|blocks| blocks.iter().any(|b| b["type"] == "image_url"))
                .map(|_| message.content.clone());
            let command = if image_content.is_none() && message.source != UserSource::SessionStartHook {
                crate::headless_commands::parse(session, &message.text)?
            } else { None };
            if let Some(command) = command {
                let requires_host = session.sdk_hooks.as_ref().is_some_and(|hooks| hooks.has_callbacks())
                    || !session.sdk_mcp.names().is_empty();
                let (cancel, mut cancelled) = tokio::sync::watch::channel(false);
                session.sdk_interrupt = Some(cancelled.clone());
                let run = async {
                    let compact = command.is_compaction();
                    let result = Box::pin(crate::headless_commands::run(cli, session, command));
                    // Compaction handles cancellation itself, including the interval
                    // between saving the boundary and finishing post-compact hooks.
                    let result = if compact {
                        result.await
                    } else {
                        tokio::select! {
                            result = result => result,
                            _ = cancelled.wait_for(|value| *value) => Err(anyhow::anyhow!("SDK command interrupted")),
                        }
                    };
                    if let Err(error) = result {
                        failed = true;
                        crate::session::emit_json(&crate::sdk_messages::error_result(
                            &session.id, &format!("{error:#}"),
                        ))?;
                    }
                    Ok(())
                };
                let (result, observed) = crate::signals::capture_turn_interrupt(pump_lifecycle(
                    Box::pin(run), &callbacks, &mcp, &permissions, &mut frames, &mut queue,
                    &mut eof, requires_host, Some(&cancel),
                )).await;
                session.sdk_interrupt = None;
                signal_scope.rearm_to(observed);
                result?;
                background_wake = !failed;
                continue;
            }
            if message.source != UserSource::SessionStartHook
                && session.sdk_overrides.prompt_suggestions
                && crate::prompt_suggestion::enabled(&session.paths.data_dir)
            {
                if let Some(ghost) = crate::prompt_suggestion::Ghost::load(session) {
                    if ghost.saved.text == message.text {
                        ghost.accept();
                    }
                }
            }
            let mut terminal = None;
            let alias =
                crate::alias_submission::sdk(session, cli, &mut message, &mut image_content);
            session.sdk_content = image_content;
            let text = match session.sdk_overrides.initial_prompt.take() {
                Some(initial) if !initial.trim().is_empty() => {
                    if message.text.trim().is_empty() {
                        initial
                    } else {
                        format!("{initial}

{}", message.text)
                    }
                }
                _ => message.text.clone(),
            };
            // Frames received while this turn runs are steered through the same
            // durable queue the REPL and Desktop fill; these handles outlive the
            // immutable borrow the turn future takes on the session.
            let steer_db = session.store.db.clone();
            let steer_session = session.id.clone();
            let replays = session.sdk_steered_replays.clone();
            replays
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clear();
            let mut steered = Vec::<SteeredFrame>::new();
            let (interrupt, interrupted) = tokio::sync::watch::channel(false);
            session.sdk_interrupt = Some(interrupted);
            // The turn's own observation: every signal waiter polled inside
            // this future records here, so the handoff below is exactly what
            // this message handled rather than whatever else saw the signal.
            let turn = Box::pin(crate::signals::capture_turn_interrupt(async {
                if let Some(literal) = alias? {
                    return session
                        .turn(
                            cli,
                            &text,
                            &mut terminal,
                            crate::session::TurnOrigin::Alias(&literal),
                        )
                        .await;
                }
                let origin = match message.source {
                    UserSource::SessionStartHook => {
                        return session
                            .turn_initial_hook(cli, &text, &mut terminal, true)
                            .await
                    }
                    UserSource::CommandLine => {
                        crate::session::TurnOrigin::command_line(cli, &message.text)
                    }
                    UserSource::Frame => crate::session::TurnOrigin::User(&message.text),
                };
                session.turn(cli, &text, &mut terminal, origin).await
            }));
            tokio::pin!(turn);
            let mut turn_failed = false;
            // The generation this message's turn observed, or `None` when no
            // waiter inside it returned for an OS signal.
            let handled = loop {
                tokio::select! {
                    (result, observed)=&mut turn=>{if let Err(error)=result {turn_failed=true;failed=true;if !error.is::<crate::output::ReportedError>() {crate::session::emit_json(&crate::sdk_messages::error_result(&session.id,&format!("{error:#}")))?;}}break observed;},
                    frame=frames.recv(),if !eof=>match frame {
                        None=>{
                            eof=true;
                            if callbacks.has_pending() || mcp.has_pending() || session.sdk_hooks.as_ref().is_some_and(|runtime| runtime.has_callbacks()) || !session.sdk_mcp.names().is_empty() {
                                session.engine.cancel_turn(&session.id).await;
                                callbacks.close();mcp.close();session.sdk_mcp.clear();permissions.closed.store(true,Ordering::SeqCst);permissions.cancel().await;
                                failed=true;turn_failed=true;queue.clear();
                                discard_steered(&steer_db,&steer_session,&mut steered);
                                crate::session::emit_json(&crate::sdk_messages::error_result(&session.id,"SDK input closed while a hook or MCP host was required"))?;
                                break None;
                            }
                            callbacks.close();mcp.close();permissions.closed.store(true,Ordering::SeqCst);permissions.cancel().await;
                        },
                        Some(Err(error))=>{session.engine.cancel_turn(&session.id).await;callbacks.cancel_all();mcp.cancel_all();permissions.cancel().await;return Err(error)},
                        Some(Ok(Frame::User(mut user)))=>{
                            user.action = Default::default();
                            ensure!(queue.len()+steered.len()<32,"SDK pending user queue exceeds 32 messages");
                            if steers_mid_turn(&user,&steer_session) {
                                let mut user=user;
                                let uuid=user.uuid.clone().unwrap_or_else(||uuid::Uuid::new_v4().to_string());
                                user.uuid=Some(uuid.clone());
                                match input_queue::enqueue(&steer_db,&steer_session,&uuid,user.content.clone(),QueueMode::Steer, input_queue::QueueOrigin::User) {
                                    Ok(item) if !steered.iter().any(|frame|frame.item_id==item.id) => {
                                        let mut envelope=user.envelope.clone();
                                        envelope["uuid"]=json!(uuid);
                                        replays.lock().unwrap_or_else(|error|error.into_inner()).insert(format!("queue-input-{}",item.id),envelope);
                                        steered.push(SteeredFrame{item_id:item.id,message:user});
                                    },
                                    // The same frame sent twice stays one queue item.
                                    Ok(_)=>{},
                                    Err(error)=>{
                                        // Steering needs the durable queue; otherwise the
                                        // frame keeps its long-standing next-turn behavior.
                                        eprintln!("Steering unavailable; the message runs after this turn: {error:#}");
                                        queue.push_back(user);
                                    },
                                }
                            } else {
                                queue.push_back(user);
                            }
                        },
                        Some(Ok(Frame::Response(value)))=>{route_response(&permissions, &callbacks, &mcp, &value).await?;},
                        Some(Ok(Frame::Control(value)))=>{
                            if value["request"]["subtype"]=="initialize" {
                                response(&value["request_id"],Err(anyhow::anyhow!("Already initialized")))?;
                                continue;
                            }
                            if value["request"]["subtype"]=="interrupt" {
                                failed=true;turn_failed=true;
                                interrupt.send_replace(true);
                                // Stop tool execution before releasing cancelled hook waiters.
                                // The Session future remains live to drain and finalize the turn.
                                session.engine.cancel_turn(&session.id).await;
                                callbacks.cancel_all();
                                mcp.cancel_all();
                                permissions.cancel().await;
                                response(&value["request_id"],Ok(json!({})))?;
                                continue;
                            }
                            let request = &value["request"];
                            if let Some(result) = crate::sdk_queries::read_only(session, request).await {
                                response(&value["request_id"], result)?;
                                continue;
                            }
                            match request["subtype"].as_str() {
                                Some("cancel_async_message") => {
                                    // A steered frame already left the local queue.
                                    let queued=cancel_queued(&mut queue,request)?;
                                    let cancelled=queued["cancelled"].as_bool().unwrap_or(false)
                                        ||cancel_steered(&steer_db,&steer_session,&mut steered,request);
                                    response(&value["request_id"],Ok(json!({"cancelled":cancelled})))?
                                },
                                Some("set_permission_mode") => response(&value["request_id"], set_permission_mode(session, request).await)?,
                                _ => response(&value["request_id"],Err(anyhow::anyhow!("Control changes require an idle session; interrupt the active turn first")))?,
                            }
                        },
                    },
                }
            };
            mcp.cancel_all();
            permissions.cancel().await;
            // Frames the turn never read run next, exactly once; delivered ones
            // map their UUID onto the handoff row they were saved as.
            let delivered = reconcile_steered(&steer_db,&steer_session,&mut steered,&mut queue)?;
            let delivered_rows: std::collections::HashSet<String> = delivered.iter().map(|(_,id)|id.clone()).collect();
            answered.extend(delivered);
            // The pinned turn still borrows the session; record the id next iteration.
            if let Some(id) = crate::sdk_operations::latest_user_message(session, &delivered_rows)? {
                answered.push((message_uuid, id));
            }
            let pending = session.pending_suggestion.lock().unwrap().take();
            if let Some(pending) = pending.filter(|_| !turn_failed && queue.is_empty()) {
                suggestions.spawn(deepseek_code_core::foreground::inherit(pending.generate()));
            }
            // Signals the turn handled must not end the session; one that
            // arrived after the turn stopped watching still does.
            signal_scope.rearm_to(handled);
            background_wake = !turn_failed;
            continue;
        }
        if background_wake && !crate::background_commands::max_turns_reached(session, cli.max_turns)
        {
            // Finished managed work becomes a durable task notification; a
            // queued item starts the next turn with the same frame pump.
            crate::background_commands::collect_completed(session)?;
            if let Some(item) = crate::background_commands::next_idle_input(session)? {
                let (notification_failed, notification_handled) = Box::pin(run_notification_turn(
                    cli,
                    session,
                    item,
                    &callbacks,
                    &mcp,
                    &permissions,
                    &mut frames,
                    &mut queue,
                    &mut eof,
                ))
                .await?;
                // A signal this turn watched and handled must not end the SDK
                // input loop right after the turn returns.
                signal_scope.rearm_to(notification_handled);
                if notification_failed {
                    failed = true;
                    background_wake = false;
                }
                continue;
            }
        }
        let managed = background_wake
            && !crate::background_commands::max_turns_reached(session, cli.max_turns)
            && crate::background_commands::has_managed_background(session);
        if eof && suggestions.is_empty() && !managed {
            break;
        }
        match tokio::select! {
            biased;
            _ = signal_scope.interrupted() => bail!("SDK input interrupted"),
            frame = frames.recv(), if !eof => frame,
            result = suggestions.join_next(), if !suggestions.is_empty() => {
                match result {
                    Some(Ok(Ok(Some(text)))) => emit_prompt_suggestion(session, &text)?,
                    Some(Ok(Err(error))) if cli.verbose => eprintln!("Prompt suggestion skipped: {error:#}"),
                    _ => {}
                }
                continue;
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(150)), if managed => {
                continue;
            }
        }
        {
            None => {
                eof = true;
                callbacks.close();
                mcp.close();
                session.sdk_mcp.clear();
            }
            Some(Err(error)) => return Err(error),
            Some(Ok(Frame::User(user))) => queue.push_back(user),
            Some(Ok(Frame::Control(value))) => {
                idle_control(cli, &mut initialization, session, &value).await?
            }
            Some(Ok(Frame::Response(value))) => {
                route_response(&permissions, &callbacks, &mcp, &value).await?
            }
        }
    }
    if failed {
        return Err(crate::output::ReportedError(
            "One or more SDK turns failed or were interrupted".into(),
        )
        .into());
    }
    Ok(())
}

/// Runs one queued notification turn while the host can still interrupt it.
/// User frames queue for the next turn; an interrupt cancels the turn the same
/// way the mid-turn control does. Returns whether the turn failed and the
/// signal generation it handled, so the outer input loop can rearm.
async fn run_notification_turn(
    cli: &Cli,
    session: &mut Session,
    item: deepseek_code_core::services::input_queue::QueueItem,
    callbacks: &crate::sdk_hooks::Broker,
    mcp: &crate::sdk_control::Broker,
    permissions: &Permissions,
    frames: &mut tokio::sync::mpsc::Receiver<Result<Frame>>,
    queue: &mut VecDeque<UserMessage>,
    eof: &mut bool,
) -> Result<(bool, Option<u64>)> {
    let (interrupt, interrupted) = tokio::sync::watch::channel(false);
    session.sdk_interrupt = Some(interrupted);
    // Every return path clears the receiver: an idle notification turn must not
    // leave a stale interrupt watch behind for the next wait or user turn.
    let outcome: Result<(bool, Option<u64>)> = async {
        let session = &*session;
        let mut input = None;
        let turn = Box::pin(crate::signals::capture_turn_interrupt(
            session.dispatch_input(cli, item, &mut input),
        ));
        tokio::pin!(turn);
        let mut failed = false;
        loop {
            tokio::select! {
                (result, handled) = &mut turn => {
                    if let Err(error) = result {
                        failed = true;
                        if !error.is::<crate::output::ReportedError>() {
                            crate::session::emit_json(&crate::sdk_messages::error_result(
                                &session.id,
                                &format!("{error:#}"),
                            ))?;
                        }
                    }
                    break Ok((failed, handled));
                }
                frame = frames.recv(), if !*eof => match frame {
                    None => {
                        *eof = true;
                        let host_required = callbacks.has_pending()
                            || mcp.has_pending()
                            || session.sdk_hooks.as_ref().is_some_and(|runtime| runtime.has_callbacks())
                            || !session.sdk_mcp.names().is_empty();
                        callbacks.close();
                        mcp.close();
                        session.sdk_mcp.clear();
                        permissions.closed.store(true, Ordering::SeqCst);
                        permissions.cancel().await;
                        if host_required {
                            // The turn cannot receive the reply it waits for.
                            session.engine.cancel_turn(&session.id).await;
                            queue.clear();
                            failed = true;
                            crate::session::emit_json(&crate::sdk_messages::error_result(
                                &session.id,
                                "SDK input closed while a hook or MCP host was required",
                            ))?;
                        }
                    }
                    Some(Err(error)) => {
                        session.engine.cancel_turn(&session.id).await;
                        callbacks.cancel_all();
                        mcp.cancel_all();
                        permissions.cancel().await;
                        break Err(error);
                    }
                    Some(Ok(Frame::User(mut user))) => {
                        user.action = Default::default();
                        ensure!(
                            queue.len() < 32,
                            "SDK pending user queue exceeds 32 messages"
                        );
                        queue.push_back(user);
                    }
                    Some(Ok(Frame::Response(value))) => {
                        route_response(permissions, callbacks, mcp, &value).await?
                    }
                    Some(Ok(Frame::Control(value))) => {
                        let request = &value["request"];
                        if let Some(result) = crate::sdk_queries::read_only(session, request).await {
                            response(&value["request_id"], result)?;
                            continue;
                        }
                        match request["subtype"].as_str() {
                            Some("interrupt") => {
                                failed = true;
                                interrupt.send_replace(true);
                                session.engine.cancel_turn(&session.id).await;
                                callbacks.cancel_all();
                                mcp.cancel_all();
                                permissions.cancel().await;
                                response(&value["request_id"], Ok(json!({})))?;
                            }
                            Some("initialize") => {
                                response(&value["request_id"], Err(anyhow::anyhow!("Already initialized")))?;
                            }
                            Some("set_permission_mode") => {
                                response(&value["request_id"], set_permission_mode(session, request).await)?;
                            }
                            _ => response(
                                &value["request_id"],
                                Err(anyhow::anyhow!(
                                    "Control changes require an idle session; interrupt the active turn first"
                                )),
                            )?,
                        }
                    }
                },
            }
        }
    }
    .await;
    session.sdk_interrupt = None;
    outcome
}

fn emit_prompt_suggestion(session: &Session, suggestion: &str) -> Result<()> {
    crate::session::emit_json(&json!({
        "type":"prompt_suggestion",
        "suggestion":suggestion,
        "uuid":uuid::Uuid::new_v4().to_string(),
        "session_id":session.id
    }))
}

async fn route_response(
    permissions: &Permissions,
    callbacks: &crate::sdk_hooks::Broker,
    mcp: &crate::sdk_control::Broker,
    value: &Value,
) -> Result<()> {
    let id = value["response"]["request_id"]
        .as_str()
        .context("Missing response request_id")?;
    if callbacks.owns(id) {
        callbacks.respond(value)
    } else if mcp.owns(id) {
        mcp.respond(value)
    } else {
        permissions.respond(value).await
    }
}

// SessionStart and local slash commands can invoke SDK callbacks. Keep reading
// replies and queue later user frames while the operation borrows the session.
async fn pump_lifecycle(
    future: impl std::future::Future<Output = Result<()>>,
    callbacks: &crate::sdk_hooks::Broker,
    mcp: &crate::sdk_control::Broker,
    permissions: &Permissions,
    frames: &mut tokio::sync::mpsc::Receiver<Result<Frame>>,
    queue: &mut VecDeque<UserMessage>,
    eof: &mut bool,
    requires_host: bool,
    command_cancel: Option<&tokio::sync::watch::Sender<bool>>,
) -> Result<()> {
    tokio::pin!(future);
    // One scope for the whole pump: control replies are handled between waits,
    // and a signal received then must still interrupt startup.
    let mut interrupt = crate::signals::interrupt_scope();
    loop {
        tokio::select! {
            result = &mut future => return result,
            _ = interrupt.interrupted(), if !command_cancel.is_some_and(|tx| *tx.borrow()) => {
                let Some(cancel) = command_cancel else { bail!("SDK startup interrupted") };
                cancel.send_replace(true);
            },
            frame = frames.recv(), if !*eof => match frame {
                None => {
                    *eof = true;
                    let host_disconnected = callbacks.has_pending() || mcp.has_pending();
                    callbacks.close();mcp.close();permissions.closed.store(true,Ordering::SeqCst);permissions.cancel().await;
                    if let Some(cancel) = command_cancel {
                        if host_disconnected {
                            cancel.send_replace(true);
                        }
                    } else {
                        ensure!(!requires_host || queue.is_empty(), "SDK input closed during startup hook callback");
                    }
                },
                Some(Err(error)) => return Err(error),
                Some(Ok(Frame::Response(value))) => route_response(permissions,callbacks,mcp,&value).await?,
                Some(Ok(Frame::User(mut user))) => { user.action = Default::default(); ensure!(queue.len()<32,"SDK pending user queue exceeds 32 messages");queue.push_back(user); },
                Some(Ok(Frame::Control(value))) => {
                    if value["request"]["subtype"]=="interrupt" {
                        callbacks.cancel_all();
                        mcp.cancel_all();
                        response(&value["request_id"],Ok(json!({})))?;
                        let Some(cancel) = command_cancel else { bail!("SDK startup interrupted") };
                        cancel.send_replace(true);
                        continue;
                    }
                    // Startup only begins after initialization (or the first user
                    // turn), so a repeated initialize gets the same answer as mid-turn.
                    if value["request"]["subtype"]=="initialize" {
                        response(&value["request_id"],Err(anyhow::anyhow!("Already initialized")))?;
                        continue;
                    }
                    let reason = match command_cancel {
                        None => "Control changes require completed session startup",
                        Some(_) => "Control changes require an idle session",
                    };
                    response(&value["request_id"], Err(anyhow::anyhow!(reason)))?;
                }
            }
        }
    }
}
