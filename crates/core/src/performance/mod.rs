//! Shared transport policy. Retries end before a response stream is exposed.
mod request_failure;

use crate::db::session_store::GlobalSetting;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub mod retry_events;

pub use request_failure::{
    find_failure, parse_failure_summary, sanitize_message, sanitize_remote_text, sanitized_chain,
    AttemptBudget, FailureSummary, IncompleteStream, RequestFailure, RequestStage,
};
pub(crate) use request_failure::sanitize_url;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorClass {
    Authentication,
    RateLimit,
    ContextLimit,
    Transient,
    Permanent,
}

impl ErrorClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::RateLimit => "rate_limit",
            Self::ContextLimit => "context_limit",
            Self::Transient => "transient",
            Self::Permanent => "permanent",
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub retry_after: Option<Duration>,
    /// Already reduced to a category and a recognized identifier; never remote
    /// free text.
    pub message: String,
    /// Validated correlation ID taken from the response before it was reduced,
    /// so per-attempt logs can be matched to server-side records.
    pub server_request_id: Option<String>,
    /// Recognized provider error identifier, used for retry decisions.
    pub remote_code: Option<String>,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Model API error {}: {}", self.status, self.message)
    }
}
impl std::error::Error for ApiError {}

pub fn classify(error: &anyhow::Error) -> ErrorClass {
    // A structured failure already carries the classification computed while
    // the typed transport error was still available.
    if let Some(failure) = find_failure(error) {
        return failure.class();
    }
    classify_raw(error)
}

/// Recognize the same overflow before and after a host serializes the failure.
pub fn is_context_overflow(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    if error.is::<crate::services::compaction::GenerationFailure>()
        || text.contains("Automatic compaction failed.")
    {
        return false;
    }
    if find_failure(error).is_some()
        || request_failure::find_in_chain::<ApiError>(error).is_some()
    {
        return classify(error) == ErrorClass::ContextLimit;
    }
    if let Some(summary) = parse_failure_summary(&text) {
        return summary.class == ErrorClass::ContextLimit.as_str();
    }
    let text = text.to_ascii_lowercase();
    [
        "exceeds the configured context window",
        "prompt is too long",
        "context_length_exceeded",
        "maximum context length",
        "input is too long",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

pub(crate) fn classify_raw(error: &anyhow::Error) -> ErrorClass {
    if let Some(api) = request_failure::find_in_chain::<ApiError>(error) {
        // A recognized permanent quota/billing error is not a temporary limit:
        // repeating the request cannot succeed and would multiply the load.
        if is_permanent_quota_error(api.remote_code.as_deref()) {
            return ErrorClass::Permanent;
        }
        return match api.status {
            401 | 403 => ErrorClass::Authentication,
            429 => ErrorClass::RateLimit,
            408 | 500..=599 => ErrorClass::Transient,
            413 => ErrorClass::ContextLimit,
            400 | 422
                if classify_remote_code(api.remote_code.as_deref()) == ErrorClass::ContextLimit
                    || (api.status == 400 && api.message.to_lowercase().contains("context")) =>
            {
                ErrorClass::ContextLimit
            }
            _ => ErrorClass::Permanent,
        };
    }
    if let Some(http) = request_failure::find_in_chain::<reqwest::Error>(error) {
        if is_transient_transport(http) {
            return ErrorClass::Transient;
        }
    }
    if request_failure::find_in_chain::<request_failure::IncompleteStream>(error).is_some() {
        return ErrorClass::Transient;
    }
    ErrorClass::Permanent
}

/// Error identifiers that mean the account cannot succeed until it is topped up
/// or its plan changes. Only identifiers are trusted: wording in a message may be
/// arbitrary remote text.
fn is_permanent_quota_error(code: Option<&str>) -> bool {
    matches!(
        code,
        Some("insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached")
    )
}

/// Connection and transfer interruptions are transient, including mid-body
/// disconnects whose underlying cause is a recoverable hyper/IO failure (e.g.
/// connection reset or unexpected EOF). Authentication, billing, request
/// parameters, redirects, builder errors and unparseable JSON responses stay
/// permanent.
fn is_transient_transport(error: &reqwest::Error) -> bool {
    // Inspect TLS before the broad is_connect fast path: certificate and
    // protocol failures also arrive as connection errors. Only this specific
    // peer alert during handshake or request send is replayable, before any
    // response is exposed.
    if let Some(tls) = tls_source(error) {
        return error.is_request()
            && matches!(
                tls,
                rustls::Error::AlertReceived(rustls::AlertDescription::BadRecordMac)
            );
    }
    if error.is_timeout() || error.is_connect() {
        return true;
    }
    if error.is_builder() || error.is_redirect() || error.status().is_some() {
        return false;
    }
    if !(error.is_request() || error.is_body() || error.is_decode()) {
        return false;
    }
    source_is_recoverable(error)
}

/// tokio-rustls stores the typed TLS failure inside io::Error(InvalidData).
/// io::Error::source can skip that inner error, so inspect get_ref as well as
/// the ordinary source chain. Never infer TLS policy from displayed text.
fn tls_source<'a>(mut cause: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    loop {
        if let Some(tls) = cause.downcast_ref::<rustls::Error>() {
            return Some(tls);
        }
        if let Some(inner) = cause
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
        {
            if let Some(tls) = tls_source(inner) {
                return Some(tls);
            }
        }
        cause = cause.source()?;
    }
}

/// Hyper and IO causes that mean the exchange was interrupted, not rejected.
fn source_is_recoverable(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(hyper) = cause.downcast_ref::<hyper::Error>() {
            // These raise when a pooled connection closes, a peer resets the
            // stream, or the request body write was aborted; a fresh attempt is safe.
            if hyper.is_incomplete_message()
                || hyper.is_canceled()
                || hyper.is_closed()
                || hyper.is_body_write_aborted()
            {
                return true;
            }
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            if matches!(
                io.kind(),
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof | NotConnected
            ) {
                return true;
            }
        }
        source = cause.source();
    }
    false
}

/// A host-facing, sanitized diagnostic for any model-request failure.
pub fn request_diagnostic(error: &anyhow::Error) -> String {
    match find_failure(error) {
        Some(failure) => failure.diagnostic(),
        None => sanitized_chain(error),
    }
}

pub async fn checked_response(mut response: reqwest::Response) -> Result<reqwest::Response> {
    observe_rate_limits(&response);
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let target_url = response.url().clone();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .map(|seconds| Duration::from_secs(seconds.min(300)));
    // Remote headers are untrusted too: reduce the media type before it can be
    // echoed into a diagnostic, a snapshot or a stored error.
    let content_type = safe_media_type(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default(),
    );
    // Correlation IDs are read here, while the structured document still exists,
    // because the summary that follows deliberately drops every free-text field.
    let server_request_id = response_request_id(&response);
    let body = read_bounded(&mut response).await;
    let parsed = serde_json::from_slice::<serde_json::Value>(&body).ok();
    let server_request_id = server_request_id.or_else(|| {
        parsed
            .as_ref()
            .and_then(|value| body_request_id(value))
    });
    let remote_code = parsed.as_ref().and_then(remote_error_code);
    Err(anyhow::Error::new(ApiError {
        status,
        retry_after,
        message: safe_remote_error(&body, &content_type),
        server_request_id,
        remote_code,
    })
    .context(request_failure::RequestTargetUrl(target_url)))
}

/// Only a recognized media type may leave this function; parameters and any
/// custom text are dropped, and anything unknown becomes `unknown`.
pub fn safe_media_type(raw: &str) -> String {
    let essence = raw
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "application/json"
        | "text/plain"
        | "text/event-stream"
        | "text/html"
        | "application/xml"
        | "text/xml"
        | "application/octet-stream"
        | "application/problem+json" => essence,
        "" => "unspecified".to_owned(),
        _ => "unknown".to_owned(),
    }
}

/// Correlation headers used by the major providers. The value must be a UUID.
fn response_request_id(response: &reqwest::Response) -> Option<String> {
    [
        "x-request-id",
        "request-id",
        "x-amzn-requestid",
        "x-goog-request-id",
        "openai-request-id",
    ]
    .iter()
    .find_map(|name| {
        let value = response.headers().get(*name)?.to_str().ok()?;
        validated_request_id(value)
    })
}

fn body_request_id(value: &serde_json::Value) -> Option<String> {
    ["request_id", "requestId", "id"]
        .iter()
        .find_map(|key| value.get(*key).and_then(|id| id.as_str()))
        .and_then(validated_request_id)
        .or_else(|| {
            value
                .get("error")
                .and_then(|error| error.get("request_id"))
                .and_then(|id| id.as_str())
                .and_then(validated_request_id)
        })
}

/// A correlation ID is only useful if it is exactly a UUID; anything longer or
/// otherwise shaped could carry arbitrary remote text.
fn validated_request_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (trimmed.len() <= 64)
        .then(|| uuid::Uuid::parse_str(trimmed).ok())
        .flatten()
        .map(|id| id.to_string())
}

/// Classify a recognized provider error identifier. Unknown identifiers stay
/// permanent: an unrecognized mid-stream error is not evidence of a transient
/// transport fault, so it must not trigger blind repetition.
pub(crate) fn classify_remote_code(code: Option<&str>) -> ErrorClass {
    match code {
        Some(
            "authentication_error" | "invalid_api_key" | "unauthenticated" | "permission_error"
            | "permission_denied",
        ) => ErrorClass::Authentication,
        Some("rate_limit_error" | "rate_limit_exceeded") => ErrorClass::RateLimit,
        Some("context_length_exceeded" | "request_too_large") => ErrorClass::ContextLimit,
        Some(
            "overloaded_error" | "api_error" | "server_error" | "internal_error"
            | "deadline_exceeded" | "unavailable" | "resource_exhausted",
        ) => ErrorClass::Transient,
        _ => ErrorClass::Permanent,
    }
}

/// A validated correlation ID carried by a stream error event.
pub(crate) fn remote_event_request_id(value: &serde_json::Value) -> Option<String> {
    body_request_id(value)
}

/// The recognized provider error identifier, when the value is on the known list.
pub fn remote_error_code(value: &serde_json::Value) -> Option<String> {
    [
        &["error", "code"][..],
        &["error", "type"][..],
        &["code"][..],
        &["type"][..],
    ]
    .iter()
    .find_map(|path| lookup(value, path))
    .and_then(known_error_identifier)
    .map(str::to_owned)
}

/// A remote error body may echo the request, including prompt text, and no rule
/// over free text can prove that it does not. Only a fixed vocabulary leaves this
/// function: a category derived from recognized wording, and a known error
/// identifier such as `invalid_request_error`. The body itself never reaches a
/// diagnostic, log line, event or stored error.
pub fn safe_remote_error(body: &[u8], content_type: &str) -> String {
    let text = match std::str::from_utf8(body) {
        Ok(text) => text.trim(),
        Err(_) => {
            return format!(
                "service returned HTTP error with a non-UTF-8 body ({}, {} bytes)",
                safe_media_type(content_type),
                body.len()
            )
        }
    };
    if text.is_empty() {
        return "service returned an HTTP error without a body".to_owned();
    }
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => summarize_remote_error(&value, content_type, body.len()),
        Err(_) => remote_error_summary(remote_error_category(text), None, content_type, body.len()),
    }
}

/// The same policy for a remote value that is already parsed, such as a stream
/// event reporting an upstream failure.
pub fn safe_remote_value(value: &serde_json::Value) -> String {
    summarize_remote_error(value, "application/json", 0)
}

/// Read the recognizable error fields, then reduce them to fixed vocabulary.
fn summarize_remote_error(value: &serde_json::Value, content_type: &str, bytes: usize) -> String {
    let mut candidates: Vec<String> = Vec::new();
    for path in [
        &["error", "message"][..],
        &["error", "detail"][..],
        &["error_description"][..],
        &["message"][..],
        &["detail"][..],
    ] {
        if let Some(text) = lookup(value, path).filter(|text| !text.is_empty()) {
            let text = text.to_owned();
            if !candidates.contains(&text) {
                candidates.push(text);
            }
        }
    }
    // Identifiers come from a closed vocabulary, so reproducing one cannot carry
    // a request echo even where the same field would otherwise hold free text.
    let identifier = [
        &["error", "code"][..],
        &["error", "type"][..],
        &["code"][..],
        &["type"][..],
    ]
    .iter()
    .find_map(|path| lookup(value, path))
    .and_then(known_error_identifier);
    let mut category = remote_error_category(&candidates.join(" "));
    if category.is_none() && identifier.is_none() {
        // A bare `error` string is still a candidate for recognized wording.
        if let Some(text) = value.get("error").and_then(|error| error.as_str()) {
            category = remote_error_category(text);
        }
    }
    remote_error_summary(category, identifier, content_type, bytes)
}

fn lookup<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str().map(str::trim)
}

/// Project error identifiers, shared by the major providers. A value that is not
/// on this list is treated as free text and never reproduced.
const KNOWN_ERROR_IDENTIFIERS: [&str; 29] = [
    "invalid_request_error",
    "invalid_request",
    "authentication_error",
    "invalid_api_key",
    "unauthenticated",
    "permission_error",
    "permission_denied",
    "unsupported_country_region_territory",
    "regionerror",
    "not_found_error",
    "model_not_found",
    "not_found",
    "rate_limit_error",
    "rate_limit_exceeded",
    "insufficient_quota",
    "quota_exceeded",
    "billing_hard_limit_reached",
    "context_length_exceeded",
    "request_too_large",
    "content_filter",
    "api_error",
    "server_error",
    "internal_error",
    "overloaded_error",
    "deadline_exceeded",
    "unavailable",
    "resource_exhausted",
    "failed_precondition",
    "missingsessionid",
];

fn known_error_identifier(text: &str) -> Option<&'static str> {
    let lower = text.trim().to_ascii_lowercase();
    KNOWN_ERROR_IDENTIFIERS
        .iter()
        .copied()
        .find(|known| *known == lower)
}

/// Map recognized wording to a category. Detection and reproduction are separate
/// steps: only the category can leave the function.
fn remote_error_category(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if has(&[
        "not available in your country",
        "country, region, or territory",
        "unsupported_country_region_territory",
    ]) {
        // Gateways answer this for a model the account's region cannot use.
        Some("model unavailable in this region")
    } else if has(&[
        "context length",
        "context_length",
        "context window",
        "maximum context",
        "too many tokens",
    ]) {
        Some("context window exceeded")
    } else if has(&[
        "unauthorized",
        "authentication",
        "forbidden",
        "api key",
        "api_key",
        "credential",
        "permission",
        "unauthenticated",
    ]) {
        Some("authentication failed")
    } else if has(&["rate limit", "rate_limit", "too many requests", "slow down"]) {
        Some("rate limited")
    } else if has(&[
        "overloaded",
        "timeout",
        "timed out",
        "unavailable",
        "temporarily",
        "retry later",
        "deadline",
    ]) {
        Some("temporarily unavailable")
    } else if has(&["quota", "billing", "insufficient", "payment", "balance"]) {
        Some("billing or quota error")
    } else if has(&[
        "invalid",
        "bad request",
        "malformed",
        "unsupported",
        "missing",
        "required",
        "not found",
        "not_found",
        "too large",
    ]) {
        Some("invalid request")
    } else {
        None
    }
}

/// Everything here is built from this crate's own vocabulary; `content_type` and
/// a byte count are the only data taken from the response.
fn remote_error_summary(
    category: Option<&str>,
    identifier: Option<&str>,
    content_type: &str,
    bytes: usize,
) -> String {
    match (category, identifier) {
        (Some(category), Some(identifier)) => {
            format!("service reported an error: {category} ({identifier}); content omitted")
        }
        (Some(category), None) => {
            format!("service reported an error: {category}; content omitted")
        }
        (None, Some(identifier)) => {
            format!("service reported an error ({identifier}); content omitted")
        }
        (None, None) => format!(
            "service returned an HTTP error with no recognized error classification ({}, {bytes} bytes); content omitted",
            safe_media_type(content_type)
        ),
    }
}

/// Read only as much of an error body as a diagnostic could ever use.
async fn read_bounded(response: &mut reqwest::Response) -> Vec<u8> {
    const LIMIT: usize = 64 * 1024;
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = LIMIT.saturating_sub(body.len());
                if room == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                if chunk.len() >= room {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    body
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RateLimitState {
    pub origin: String,
    pub requests_remaining: Option<u64>,
    pub tokens_remaining: Option<u64>,
    pub requests_reset: Option<String>,
    pub observed_at: String,
}
static RATE_LIMITS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<String, RateLimitState>>,
> = std::sync::LazyLock::new(Default::default);

fn observe_rate_limits(response: &reqwest::Response) {
    let headers = response.headers();
    let number = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| headers.get(*name)?.to_str().ok()?.parse::<u64>().ok())
    };
    let requests_remaining = number(&[
        "anthropic-ratelimit-requests-remaining",
        "x-ratelimit-remaining-requests",
    ]);
    let tokens_remaining = number(&[
        "anthropic-ratelimit-tokens-remaining",
        "x-ratelimit-remaining-tokens",
    ]);
    if requests_remaining.is_none() && tokens_remaining.is_none() {
        return;
    }
    let origin = response.url().origin().ascii_serialization();
    let requests_reset = [
        "anthropic-ratelimit-requests-reset",
        "x-ratelimit-reset-requests",
    ]
    .iter()
    .find_map(|name| {
        headers
            .get(*name)?
            .to_str()
            .ok()
            .map(|v| v.chars().take(80).collect())
    });
    if let Ok(mut states) = RATE_LIMITS.lock() {
        if states.len() >= 128 && !states.contains_key(&origin) {
            states.pop_first();
        }
        states.insert(
            origin.clone(),
            RateLimitState {
                origin,
                requests_remaining,
                tokens_remaining,
                requests_reset,
                observed_at: chrono::Utc::now().to_rfc3339(),
            },
        );
    }
}
pub fn rate_limits() -> Vec<RateLimitState> {
    RATE_LIMITS
        .lock()
        .map(|states| states.values().cloned().collect())
        .unwrap_or_default()
}

/// Shared count of HTTP attempts for one model request.
///
/// The adapter records every attempt it really makes; the tool loop reads the
/// value when a stream ends so a clean end-of-stream does not report `unknown`
/// for data the send layer already had. A value of zero means nothing was
/// observed (for example a built-in adapter with its own transport) and stays
/// unknown — it is never defaulted to one.
#[derive(Debug, Clone, Default)]
pub struct AttemptCounter {
    attempts: std::sync::Arc<std::sync::atomic::AtomicU32>,
    status: std::sync::Arc<std::sync::atomic::AtomicU16>,
}

impl AttemptCounter {
    pub fn set_attempts(&self, attempts: u32) {
        self.attempts
            .store(attempts, std::sync::atomic::Ordering::Release);
    }

    pub fn attempts(&self) -> Option<u32> {
        match self.attempts.load(std::sync::atomic::Ordering::Acquire) {
            0 => None,
            attempts => Some(attempts),
        }
    }

    /// The HTTP status of the attempt that produced the response being read.
    pub fn set_status(&self, status: u16) {
        self.status
            .store(status, std::sync::atomic::Ordering::Release);
    }

    /// Forget the previous response before a new attempt opens, so a failed
    /// reconnect never inherits an older HTTP status.
    pub fn clear_status(&self) {
        self.status
            .store(0, std::sync::atomic::Ordering::Release);
    }

    pub fn status(&self) -> Option<u16> {
        match self.status.load(std::sync::atomic::Ordering::Acquire) {
            0 => None,
            status => Some(status),
        }
    }
}

pub async fn retry_with_backoff<F, Fut, T>(f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    crate::config::OrchestrationConfig::init_global()?;
    let budget = AttemptBudget::configured();
    retry_with_backoff_budget(f, &budget).await
}

/// Retry one HTTP attempt at a time under a shared budget, so the send layer
/// and the pre-content stream layer cannot multiply the configured maximum.
/// Every failed attempt is wrapped in a sanitized [`RequestFailure`] that keeps
/// the classification and the number of attempts actually made.
pub async fn retry_with_backoff_budget<F, Fut, T>(mut f: F, budget: &AttemptBudget) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    loop {
        let Some(_) = budget.take() else {
            return Err(anyhow::Error::new(RequestFailure::budget_exhausted(
                budget.used(),
            )));
        };
        let started = std::time::Instant::now();
        match f().await {
            Ok(value) => {
                retry_events::emit(budget, "response_received", None, None, false, Some(started.elapsed().as_millis() as u64)).await;
                return Ok(value);
            },
            Err(error) => {
                let attempts = budget.used();
                let retryable = matches!(
                    classify(&error),
                    ErrorClass::RateLimit | ErrorClass::Transient
                );
                let failure = retry_events::safe_failure(&error, attempts);
                if !retryable || budget.remaining() == 0 {
                    retry_events::emit(budget, "failed", Some(failure), None, false, Some(started.elapsed().as_millis() as u64)).await;
                    return Err(anyhow::Error::new(RequestFailure::from_error(
                        &error, attempts,
                    )));
                }
                let retry_after = request_failure::find_in_chain::<ApiError>(&error).and_then(|e| e.retry_after);
                let delay = retry_events::delay(attempts, retry_after);
                retry_events::emit(budget, "retry_wait", Some(failure), Some(delay), retry_after.is_some(), Some(started.elapsed().as_millis() as u64)).await;
                // Dropping the caller cancels this delay and prevents another attempt.
                tokio::time::sleep(delay).await;
            }
        }
    }
}

/// Endpoints known to take a system-role message after the first user
/// message, as the reference CLI sends: DeepSeek (both protocols, verified)
/// and Anthropic. Other servers keep the whole prompt in the system field.
pub fn accepts_mid_system(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).ok().and_then(|url| url.host_str().map(str::to_ascii_lowercase)).is_some_and(|host| {
        host == "deepseek.com" || host.ends_with(".deepseek.com") || host == "api.anthropic.com"
    })
}

/// Index after the first user message, where the reference CLI places its
/// environment message.
fn after_first_user(messages: &[serde_json::Value]) -> Option<usize> {
    messages.iter().position(|message| message["role"] == "user").map(|index| index + 1)
}

/// Anthropic body: keep only a composed prompt's static sections in `system`
/// and send its per-session tail (environment, skills, project) as a system
/// message after the first user message, so `system` is the same for every
/// session and project and shares one cache entry.
pub fn move_system_tail(body: &mut serde_json::Value) {
    let Some((fixed, tail)) = body["system"].as_str().and_then(crate::prompt::split_tail) else { return };
    let Some(at) = body["messages"].as_array().and_then(|messages| after_first_user(messages)) else { return };
    body["system"] = serde_json::json!(fixed);
    body["messages"].as_array_mut().unwrap().insert(at, serde_json::json!({"role":"system","content":tail}));
}

/// Chat Completions body: the same move for a leading system message.
pub fn move_system_tail_chat(body: &mut serde_json::Value) {
    let Some(messages) = body["messages"].as_array_mut() else { return };
    if messages.first().is_none_or(|first| first["role"] != "system") { return }
    let Some((fixed, tail)) = messages[0]["content"].as_str().and_then(crate::prompt::split_tail) else { return };
    let Some(at) = after_first_user(messages) else { return };
    messages[0]["content"] = serde_json::json!(fixed);
    messages.insert(at, serde_json::json!({"role":"system","content":tail}));
}

/// Mark stable prefixes only; no cache of generated answers is created. Composed
/// system prompts get one breakpoint per static section, like the reference CLI.
pub fn apply_prompt_cache(body: &mut serde_json::Value) {
    let ephemeral = || serde_json::json!({"type":"ephemeral"});
    if let Some(system) = body.get("system").and_then(|s| s.as_str()) {
        if let Some(blocks) = crate::prompt::cache_blocks(system) {
            body["system"] = blocks.into_iter().map(|(text, cached)| {
                let mut block = serde_json::json!({"type":"text","text":text});
                if cached { block["cache_control"] = ephemeral(); }
                block
            }).collect();
        } else if system.len() >= 4096 {
            body["system"] = serde_json::json!([{"type":"text","text":system,"cache_control":ephemeral()}]);
        }
    }
}

/// Locations assigned by the Anthropic conversation request builder. Store only
/// positions in the request trajectory, never system text or tool results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AnthropicCacheBreakpoints {
    system: Vec<usize>,
    conversation: Vec<(usize, usize)>,
}

impl AnthropicCacheBreakpoints {
    pub(crate) fn capture(body: &serde_json::Value) -> Self {
        let marked = |block: &serde_json::Value| block.get("cache_control").is_some();
        let system = body["system"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, block)| marked(block).then_some(index))
            .collect();
        let mut conversation = Vec::new();
        for (row, message) in body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            for (block, content) in message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if marked(content) {
                    conversation.push((row, block));
                }
            }
        }
        Self {
            system,
            conversation,
        }
    }

    pub(crate) fn restore(&self, body: &mut serde_json::Value) {
        let current = Self::capture(body);
        if current == *self || self.system.len() + self.conversation.len() > 4 {
            return;
        }
        if self
            .system
            .iter()
            .any(|&i| body["system"][i]["type"] != "text")
        {
            return;
        }
        for &(row, block) in &self.conversation {
            let message = &body["messages"][row];
            let content = &message["content"];
            if message["role"] != "user"
                || !(block == 0 && content.as_str().is_some_and(|s| !s.is_empty())
                    || cacheable_user_block(&content[block]))
            {
                // A partial compaction may exclude the marked exchange.
                return;
            }
        }
        for i in current.system {
            body["system"][i]
                .as_object_mut()
                .unwrap()
                .remove("cache_control");
        }
        for (row, block) in current.conversation {
            body["messages"][row]["content"][block]
                .as_object_mut()
                .unwrap()
                .remove("cache_control");
        }
        let marker = serde_json::json!({"type":"ephemeral"});
        for &i in &self.system {
            body["system"][i]["cache_control"] = marker.clone();
        }
        for &(row, block) in &self.conversation {
            let content = &mut body["messages"][row]["content"];
            if content.is_string() {
                *content = serde_json::json!([{"type":"text","text":content.take()}]);
            }
            content[block]["cache_control"] = marker.clone();
        }
    }
}

fn cacheable_user_block(block: &serde_json::Value) -> bool {
    match block["type"].as_str() {
        Some("text") => block["text"].as_str().is_some_and(|text| !text.is_empty()),
        Some("tool_result" | "image" | "document") => true,
        _ => false,
    }
}

/// For agent conversations: the system breakpoints plus a rolling breakpoint on
/// the last user block, so the next turn reuses the conversation so far. One-shot
/// requests skip it because a cache write nobody reads only costs more.
pub fn apply_conversation_cache(body: &mut serde_json::Value) {
    apply_prompt_cache(body);
    let ephemeral = || serde_json::json!({"type":"ephemeral"});
    let Some(last) = body
        .get_mut("messages")
        .and_then(|m| m.as_array_mut())
        .and_then(|m| m.last_mut())
    else {
        return;
    };
    if last["role"] != "user" {
        return;
    }
    if let Some(text) = last["content"]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
    {
        last["content"] =
            serde_json::json!([{"type":"text","text":text,"cache_control":ephemeral()}]);
    } else if let Some(block) = last["content"].as_array_mut().and_then(|blocks| {
        blocks
            .iter_mut()
            .rev()
            .find(|block| cacheable_user_block(block))
    }) {
        block["cache_control"] = ephemeral();
    } else {
        return;
    }
    // Reserve the fourth breakpoint for the user. The next system breakpoint
    // still caches the identity prefix along with the coding instructions.
    if let Some(system) = body["system"].as_array_mut() {
        if system.iter().filter(|b| b.get("cache_control").is_some()).count() >= 4 {
            if let Some(first) = system.iter_mut().find(|b| b.get("cache_control").is_some()) {
                first.as_object_mut().unwrap().remove("cache_control");
            }
        }
    }
}

/// A UTF-8 byte budget including the omission marker, retaining both ends.
pub fn head_tail_preview(text: &str, limit: usize) -> String {
    preview_with_ranges(text, limit).0
}

pub(crate) mod command_lines;
pub(crate) mod command_output;
pub(crate) mod placeholder_preview;
pub(crate) use command_output::LONG_COMMAND_OUTPUT_BYTES;

/// The source ranges preserved by a head/tail preview, with their positions
/// in the rendered text. Synthetic presentation markers have no source range.
#[derive(Clone)]
pub(crate) struct PreviewRanges {
    pub(crate) head: std::ops::Range<usize>,
    pub(crate) tail: std::ops::Range<usize>,
    pub(crate) tail_offset: usize,
}

impl PreviewRanges {
    pub(crate) fn whole(len: usize) -> Self {
        Self {
            head: 0..len,
            tail: len..len,
            tail_offset: len,
        }
    }

    pub(crate) fn parts(&self) -> [(std::ops::Range<usize>, usize); 2] {
        [
            (self.head.clone(), 0),
            (self.tail.clone(), self.tail_offset),
        ]
    }

    pub(crate) fn kept(&self) -> usize {
        self.head.len() + self.tail.len()
    }
}

pub(crate) fn preview_with_ranges(text: &str, limit: usize) -> (String, PreviewRanges) {
    if text.len() <= limit {
        return (text.to_owned(), PreviewRanges::whole(text.len()));
    }
    placeholder_preview::head_tail(text, limit)
}

pub(crate) const MODEL_TOOL_OUTPUT_BYTES: usize = 16_000;

pub fn retain_tool_output(root: &std::path::Path, output: &str, preview: &str) -> String {
    retain_tool_output_with_ranges(root, output, preview, MODEL_TOOL_OUTPUT_BYTES).0
}

/// Share a stable, complete spill between model previews and history replay.
pub(crate) fn save_output_in(
    directory: &std::path::Path,
    output: &[u8],
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(directory)?;
    // Stable paths keep replayed requests identical and avoid duplicate spills.
    let digest = ring::digest::digest(&ring::digest::SHA256, output);
    let key: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let path = directory.join(format!("{key}.txt"));
    if std::fs::read(&path).is_ok_and(|bytes| bytes == output) {
        return Ok(path);
    }
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(output)?;
    file.as_file().sync_all()?;
    file.persist(&path)?;
    Ok(path)
}

/// Persist the original rendered text before choosing a preview. The note's
/// exact length counts toward the model budget, including the cache path.
pub(crate) fn save_tool_output_note(
    root: &std::path::Path,
    output: &str,
) -> std::io::Result<String> {
    let path = save_output_in(&root.join("cache/tool-outputs"), output.as_bytes())?;
    Ok(format!(
        "\nSaved tool result ({} bytes, may already be truncated by the tool): {}",
        output.len(),
        path.display()
    ))
}

/// No preview ranges are returned if persisting fails and the full original is used.
pub(crate) fn retain_tool_output_with_ranges(
    root: &std::path::Path,
    output: &str,
    preview: &str,
    limit: usize,
) -> (String, Option<PreviewRanges>) {
    if output == preview && output.len() <= limit {
        return (output.to_string(), Some(PreviewRanges::whole(output.len())));
    }
    match save_tool_output_note(root, output) {
        Ok(note) => {
            let (text, ranges) = preview_with_ranges(preview, limit.saturating_sub(note.len()));
            (format!("{text}{note}"), Some(ranges))
        }
        Err(_) => (output.to_string(), None), // Keep the only complete copy.
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RouterConfig {
    pub enabled: bool,
    pub provider_id: String,
    pub model_id: String,
}
pub fn validate_router(ctx: &crate::services::ServiceContext, config: &RouterConfig) -> Result<()> {
    if config.enabled {
        anyhow::ensure!(
            ctx.paths
                .providers()?
                .iter()
                .any(|p| p.id == config.provider_id
                    && p.enabled
                    && p.models
                        .iter()
                        .any(|m| m.id == config.model_id && m.enabled)),
            "Routing target must be an enabled configured provider and model"
        );
    }
    Ok(())
}
pub fn configure_router(
    ctx: &crate::services::ServiceContext,
    config: &RouterConfig,
) -> Result<()> {
    validate_router(ctx, config)?;
    ctx.save_global_setting(GlobalSetting::MachinePreference("performance.router"), config)
}
pub fn simple_turn(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty()
        || text.chars().count() > 160
        || text.split_whitespace().count() > 28
        || text.lines().count() > 1
        || text.contains('`')
        || text.contains("http")
        || text.contains("www.")
    {
        return false;
    }
    let lower = text.to_lowercase();
    ![
        "debug",
        "implement",
        "refactor",
        "error",
        "analy",
        "design",
        "review",
        "test",
        "plan",
        "tool",
        "shell",
        "write",
        "read",
        "file",
        "delete",
        "代码",
        "修改",
        "文件",
        "删除",
        "分析",
        "实现",
        "测试",
    ]
    .iter()
    .any(|word| lower.contains(word))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn typed_tls_causes_survive_io_wrappers_without_matching_text() {
        use rustls::{AlertDescription, CertificateError, Error};
        for tls in [
            Error::AlertReceived(AlertDescription::BadRecordMac),
            Error::AlertReceived(AlertDescription::UnknownCA),
            Error::AlertReceived(AlertDescription::ProtocolVersion),
            Error::InvalidCertificate(CertificateError::UnknownIssuer),
            Error::InvalidCertificate(CertificateError::Expired),
            Error::InvalidCertificate(CertificateError::NotValidForName),
            Error::InvalidCertificate(CertificateError::BadSignature),
        ] {
            let nested = std::io::Error::other(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                tls.clone(),
            ));
            assert_eq!(tls_source(&nested), Some(&tls));
        }
        let text = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "received fatal alert: BadRecordMac",
        );
        assert!(tls_source(&text).is_none());
    }

    #[test]
    fn permanent_errors_containing_five_are_not_retried() {
        for status in [400, 401, 403, 404, 422] {
            let error = ApiError {
                status,
                retry_after: None,
                message: "model 5 rejected input 500".into(),
                server_request_id: None,
                remote_code: None,
            }
            .into();
            assert!(!matches!(
                classify(&error),
                ErrorClass::Transient | ErrorClass::RateLimit
            ));
        }
        assert_eq!(
            classify(
                &ApiError {
                    status: 503,
                    retry_after: None,
                    message: String::new(),
                server_request_id: None,
                remote_code: None,
            }
                .into()
            ),
            ErrorClass::Transient
        );
    }
    #[tokio::test]
    async fn permanent_error_runs_once() {
        let count = std::sync::atomic::AtomicUsize::new(0);
        let result: Result<()> = retry_with_backoff(|| {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { Err(anyhow::anyhow!("invalid model 5")) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[test]
    fn cache_preserves_system_text() {
        let text = "你好".repeat(1000);
        let mut body = serde_json::json!({"system":text,"messages":[]});
        apply_prompt_cache(&mut body);
        assert_eq!(body["system"][0]["text"], text);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    }
    #[test]
    fn cache_marks_static_system_blocks_and_the_last_user_block() {
        let system = crate::prompt::compose_system_prompt(Some("rule"), crate::prompt::PromptProfile::Code);
        let mut body = serde_json::json!({"system":system,"messages":[
            {"role":"user","content":"first"},
            {"role":"assistant","content":[{"type":"text","text":"ok"}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"out"},{"type":"text","text":""}]}]});
        apply_conversation_cache(&mut body);
        let blocks = body["system"].as_array().unwrap();
        assert_eq!(blocks.iter().map(|b| b["text"].as_str().unwrap()).collect::<String>().len() + 8, system.len());
        assert_eq!(blocks.iter().map(|b| !b["cache_control"].is_null()).collect::<Vec<_>>(), [false, true, true, true, false]);
        assert_eq!(body["messages"][0]["content"], "first");
        assert_eq!(body["messages"][2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert!(body["messages"][2]["content"][1].get("cache_control").is_none());

        // The per-session tail moves after the first user message where accepted.
        let composed = crate::prompt::compose_system_prompt_in(Some("custom rule"), crate::prompt::PromptProfile::Code);
        let (fixed, tail) = crate::prompt::split_tail(&composed).unwrap();
        assert!(tail.starts_with("<additional_instructions>") && tail.contains("custom rule") && !tail.contains("# Working environment"));
        assert!(!fixed.contains("custom rule"));
        let mut moved = serde_json::json!({"system":composed,"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"ok"}]});
        move_system_tail(&mut moved);
        assert_eq!(moved["system"], fixed.as_str());
        assert_eq!(moved["messages"][1], serde_json::json!({"role":"system","content":tail}));
        apply_conversation_cache(&mut moved);
        assert!(moved["system"].as_array().unwrap().iter().all(|block| block["cache_control"]["type"] == "ephemeral"));
        // A system prompt with no per-request tail is left where it is.
        let plain = crate::prompt::compose_system_prompt_in(None, crate::prompt::PromptProfile::Code);
        assert!(crate::prompt::split_tail(&plain).is_none() && !plain.contains("# Working environment"));
        let mut untouched = serde_json::json!({"system":plain,"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"ok"}]});
        move_system_tail(&mut untouched);
        assert_eq!(untouched["system"], plain);
        assert_eq!(untouched["messages"].as_array().unwrap().len(), 2);
        let mut chat = serde_json::json!({"messages":[{"role":"system","content":composed},{"role":"user","content":"hi"}]});
        move_system_tail_chat(&mut chat);
        assert_eq!(chat["messages"][0]["content"], fixed.as_str());
        assert_eq!(chat["messages"][2]["role"], "system");
        assert!(accepts_mid_system("https://api.deepseek.com/anthropic") && accepts_mid_system("https://api.anthropic.com"));
        assert!(!accepts_mid_system("https://openrouter.ai/api") && !accepts_mid_system("not a url"));
        let mut body = serde_json::json!({"system":"short","messages":[{"role":"user","content":"hi"}]});
        apply_prompt_cache(&mut body);
        assert_eq!(body["messages"][0]["content"], "hi");
        apply_conversation_cache(&mut body);
        assert_eq!(body["system"], "short");
        assert_eq!(body["messages"][0]["content"], serde_json::json!([{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]));
    }
    #[test]
    fn region_and_session_rejections_stay_actionable_without_echoing_text() {
        // OpenCode Go answers this for a model the account's region cannot use.
        let region = serde_json::json!({
            "type": "error",
            "error": {"type": "RegionError", "message": "This model is not available in your country: fixture-prompt-echo"},
        });
        let message = safe_remote_value(&region);
        assert!(message.contains("model unavailable in this region"), "{message}");
        assert!(message.contains("regionerror"), "{message}");
        assert!(!message.contains("fixture-prompt-echo"), "{message}");
        let openai = serde_json::json!({
            "model": "gpt-6-luna",
            "error": {"code": "unsupported_country_region_territory", "message": "Country, region, or territory not supported"},
        });
        let message = safe_remote_value(&openai);
        assert!(message.contains("unsupported_country_region_territory"), "{message}");
        // A rejected request still reports the missing header by name.
        let session = serde_json::json!({
            "type": "error",
            "error": {"type": "MissingSessionID", "message": "Request is missing x-opencode-session"},
        });
        let message = safe_remote_value(&session);
        assert!(message.contains("missingsessionid"), "{message}");
        assert!(!message.contains("x-opencode-session"), "{message}");
    }
}
