//! AskUserQuestion.
use super::*;

/// A cancelled child must not leave an unreachable permission sender behind.
pub(super) struct PermissionWaiterGuard {
    pub(super) waiters: Arc<Mutex<HashMap<String, oneshot::Sender<String>>>>,
    pub(super) request_id: String,
}

impl Drop for PermissionWaiterGuard {
    fn drop(&mut self) {
        crate::native_engine::permission_response::remove_owner(&self.request_id);
        if let Ok(mut waiters) = self.waiters.try_lock() {
            waiters.remove(&self.request_id);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let waiters = self.waiters.clone();
            let id = self.request_id.clone();
            runtime.spawn(async move {
                waiters.lock().await.remove(&id);
            });
        }
    }
}

/// AskUserQuestion takes 1-4 questions; the older single `question` shape is
/// still accepted. Each returned item has the single-question shape frontends render.
fn ask_user_questions(input: &Value) -> Result<Vec<Value>> {
    let questions = match input["questions"].as_array() {
        Some(questions) => questions.clone(),
        None if input["question"].is_string() => vec![
            json!({"question":input["question"],"header":input["header"],"options":input["options"],"multiSelect":input["multiSelect"],"description":input["description"]}),
        ],
        None => anyhow::bail!("questions is required"),
    };
    anyhow::ensure!(
        (1..=4).contains(&questions.len()),
        "questions must contain 1-4 questions"
    );
    let mut seen = std::collections::HashSet::new();
    questions
        .into_iter()
        .map(|mut question| {
            let text = question["question"]
                .as_str()
                .filter(|q| !q.trim().is_empty())
                .ok_or_else(|| anyhow!("Each question needs question text"))?
                .to_owned();
            anyhow::ensure!(seen.insert(text), "Question texts must be unique");
            let options = question["options"]
                .as_array()
                .ok_or_else(|| anyhow!("Each question needs options"))?;
            anyhow::ensure!(
                input["questions"].is_null() || (2..=4).contains(&options.len()),
                "Each question needs 2-4 options"
            );
            anyhow::ensure!(
                options.iter().all(|option| option["label"]
                    .as_str()
                    .is_some_and(|label| !label.trim().is_empty())),
                "Each option needs a label"
            );
            if question["multiSelect"].is_null() {
                question["multiSelect"] = json!(false);
            }
            Ok(question)
        })
        .collect()
}

impl ToolLoopExecutor {
    /// Asks each question in turn with the single-question event every frontend
    /// already renders, then reports the answers like the reference CLI.
    pub(super) async fn execute_ask_user_question(
        &mut self,
        tool_input: &Value,
        tool_use_id: &str,
    ) -> (Value, String, bool) {
        let questions = match ask_user_questions(tool_input) {
            Ok(questions) => questions,
            Err(error) => return (tool_input.clone(), format!("Error: {error}"), true),
        };
        let mut answers = serde_json::Map::new();
        for question in questions {
            let text = question["question"].as_str().unwrap_or_default().to_owned();
            if let Some(answer) = tool_input["answers"][&text].as_str() {
                answers.insert(text, json!(answer));
                continue;
            }
            match self.ask_one_question(question, tool_use_id).await {
                Ok(Some(answer)) => {
                    answers.insert(text, json!(answer));
                }
                Ok(None) => {
                    let result = json!({"type":"ask_user_question", "answers":answers,
                        "content":"No one can answer questions in this run. Decide within the task's instructions and state your assumption in the final report.",
                        "requires_user_input":false});
                    return (tool_input.clone(), result.to_string(), false);
                }
                Err(reason) => {
                    let result = json!({"type":"ask_user_question","answers":answers,"content":reason,"is_error":true});
                    return (
                        tool_input.clone(),
                        serde_json::to_string_pretty(&result).unwrap_or_default(),
                        true,
                    );
                }
            }
        }
        let summary = answers
            .iter()
            .map(|(q, a)| format!("\"{q}\"=\"{}\"", a.as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ");
        let content = format!("User has answered your questions: {summary}. You can now continue with the user's answers in mind.");
        let result = json!({"type":"ask_user_question","answers":answers,"content":content,"requires_user_input":false});
        (
            tool_input.clone(),
            serde_json::to_string_pretty(&result).unwrap_or_default(),
            false,
        )
    }

    async fn ask_one_question(
        &mut self,
        question: Value,
        tool_use_id: &str,
    ) -> Result<Option<String>, String> {
        if !self.permission_host_available {
            return Ok(None);
        }
        let request_id = uuid::Uuid::new_v4().to_string();
        let text = question["question"].as_str().unwrap_or_default().to_owned();
        let options: Vec<String> = question["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|opt| opt["label"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let (tx, rx) = oneshot::channel::<String>();
        self.answer_waiters
            .lock()
            .await
            .insert(request_id.clone(), tx);
        let _waiter_guard = PermissionWaiterGuard {
            waiters: self.answer_waiters.clone(),
            request_id: request_id.clone(),
        };
        crate::native_engine::permission_response::register_owner(
            &request_id,
            self.conv_id.as_deref().unwrap_or_default(),
            tool_use_id,
            "question",
            question.clone(),
            None,
            None,
            None,
        );
        let _ = self
            .event_tx
            .send(EngineEvent::AskUser {
                request_id: request_id.clone(),
                tool_use_id: tool_use_id.to_owned(),
                tool_input: question,
                question: text,
                options,
            })
            .await;
        match self.wait_for_user_answer(rx).await {
            Ok(answer) => Ok(answer.ok()),
            Err(_) => {
                self.answer_waiters.lock().await.remove(&request_id);
                Err("User response timed out (300s)".into())
            }
        }
    }

    pub(super) async fn wait_for_user_answer(
        &self,
        receiver: oneshot::Receiver<String>,
    ) -> std::result::Result<
        std::result::Result<String, oneshot::error::RecvError>,
        tokio::time::error::Elapsed,
    > {
        // A supervised worker owns a durable pending mailbox. Expiring only the
        // engine waiter leaves that mailbox presenting an approval that no longer
        // exists. Cancellation/shutdown aborts the owning turn and drops receiver;
        // channel closure still resolves immediately without executing the tool.
        if self.durable_user_input {
            Ok(receiver.await)
        } else {
            timeout(Duration::from_secs(300), receiver).await
        }
    }
}

#[cfg(test)]
#[test]
fn ask_user_questions_accept_the_reference_and_legacy_shapes() {
    let option = |label: &str| json!({"label":label,"description":"d"});
    let questions = ask_user_questions(&json!({"questions":[
        {"question":"Which DB?","header":"DB","options":[option("SQLite"),option("Postgres")],"multiSelect":false},
        {"question":"Which features?","header":"Features","options":[option("A"),option("B")],"multiSelect":true}]})).unwrap();
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[1]["multiSelect"], true);
    let legacy =
        ask_user_questions(&json!({"question":"Proceed?","options":[option("Yes")]})).unwrap();
    assert_eq!(legacy[0]["question"], "Proceed?");
    assert_eq!(legacy[0]["multiSelect"], false);
    for invalid in [
        json!({"questions":[]}),
        json!({"questions":[{"question":"Q?","options":[option("only")]}]}),
        json!({"questions":[{"question":"Q?","options":[option("A"),option("B")]},{"question":"Q?","options":[option("A"),option("B")]}]}),
    ] {
        assert!(ask_user_questions(&invalid).is_err(), "{invalid}");
    }
}
