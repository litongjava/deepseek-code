//! Events the engine reports to its hosts.
use super::*;

/// Why a durable context boundary reset was emitted mid-turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextResetReason {
    PlanApproval,
    AutoCompact,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// A message the user sent while the turn ran, now given to the model
    /// after the last tool results.
    QueuedInput(crate::services::input_queue::DeliveredInput),
    /// A durable context boundary; hosts must finish the old assistant segment before it.
    ContextReset {
        session_id: String,
        boundary_id: String,
        assistant_id: Option<String>,
        reason: ContextResetReason,
    },
    /// Durable mid-turn user/peer input was appended to `messages`; hosts must
    /// seal the prior assistant segment and continue writing to `assistant_id`.
    SegmentRollover {
        session_id: String,
        assistant_id: Option<String>,
    },
    /// Progress or status notice emitted during automatic context compaction.
    CompactionNotice(String),
    CompactionCompleted(Box<crate::services::compaction::CompactionResult>),
    /// Live local-OCR progress. A phase that emitted `starting` always ends
    /// with a `done: true` frame so hosts can clear their indicator.
    OcrProgress(OcrProgressEvent),
    /// A host resource warning drained by the active turn. Idle hosts never
    /// receive it, so an unattended session cannot be woken by host load.
    ResourceAlert(crate::services::resource_monitor::ResourceAlert),
    /// Delegated task state without exposing the child's private model output.
    AgentProgress {
        address: Option<crate::db::session_store::HistoryAddress>,
        session_id: String,
        agent_type: String,
        status: String,
        tool_name: Option<String>,
    },
    RequestSnapshot(Value),
    RequestAttempt(Value),
    Text(String),
    Thinking(String),
    ToolUseStart {
        tool_use_id: String,
        tool_name: String,
        tool_input: Value,
        text_before: String,
        display_title: Option<String>,
    },
    ToolArgDelta {
        tool_use_id: String,
        delta: String,
    },
    /// Time spent running this occurrence's body, before ordered result delivery.
    ToolBodyDuration {
        tool_use_id: String,
        duration_ms: u64,
    },
    ToolUseDone {
        tool_use_id: String,
        tool_name: String,
        tool_input: Value,
        output: String,
        is_error: bool,
    },
    MessageStart {
        model: String,
    },
    MessageDelta {
        stop_reason: Option<String>,
    },
    MessageStop {
        full_text: String,
        stop_reason: Option<String>,
    },
    Error(String),
    Usage(Value),
    AskUser {
        request_id: String,
        tool_use_id: String,
        tool_input: Value,
        question: String,
        options: Vec<String>,
    },
    ToolPermission {
        request_id: String,
        tool_use_id: String,
        tool_name: String,
        input: serde_json::Value,
    },
    PipelineToolResult {
        tool_use_id: String,
        tool_name: String,
        tool_input: Value,
        output: String,
        is_error: bool,
        completed_count: usize,
        total_count: usize,
    },
    BudgetWarning {
        message: String,
        usage: u64,
        limit: u64,
    },
    /// A call made by an embedded ToolScript run. It is a real executor
    /// occurrence (its own `tool_use_id`), not a provider protocol item: the
    /// provider never emitted it, so hosts must persist it as history only and
    /// never replay it as an assistant `tool_use` / `tool_result` pair.
    NestedToolCall {
        tool_use_id: String,
        parent_tool_use_id: String,
        sequence: u64,
    },
    /// Links an executor tool occurrence (`tool_use_id`) to the originating
    /// `model_requests.id` and provider-emitted `provider_call_id`.
    ToolCallRequestLink {
        tool_use_id: String,
        request_id: String,
        provider_call_id: String,
    },
}

/// One live local-OCR progress update.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OcrProgressEvent {
    /// `"auto_image"` | `"ocr_tool"` | `"pdf_page"` (reserved for PDF OCR).
    pub phase: String,
    /// `starting`, `orienting`, `detecting`, `classifying`, `recognizing`,
    /// `cached`, `failed`, or the terminal `done`.
    pub stage: String,
    pub current: usize,
    pub total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub message: String,
    pub done: bool,
}

impl OcrProgressEvent {
    pub fn new(
        phase: impl Into<String>,
        stage: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase: phase.into(),
            stage: stage.into(),
            current: 0,
            total: 0,
            page: None,
            backend: None,
            message: message.into(),
            done: false,
        }
    }

    /// The terminal frame every started phase must emit.
    pub fn finished(phase: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            done: true,
            ..Self::new(phase, "done", message)
        }
    }

    pub fn with_counts(mut self, current: usize, total: usize) -> Self {
        self.current = current;
        self.total = total;
        self
    }

    pub fn with_page(mut self, page: Option<usize>) -> Self {
        self.page = page;
        self
    }

    pub fn with_backend(mut self, backend: Option<String>) -> Self {
        self.backend = backend;
        self
    }
}

/// Human-readable stage text shared by both OCR phases.
pub fn ocr_stage_label(stage: &str) -> &'static str {
    match stage {
        "starting" => "starting",
        "orienting" => "checking page orientation",
        "detecting" => "detecting text",
        "classifying" => "checking line orientation",
        "recognizing" => "recognizing text",
        "cached" => "using a cached result",
        "failed" => "failed",
        "done" => "finished",
        _ => "working",
    }
}
