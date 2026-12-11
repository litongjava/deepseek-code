//! Retry a disconnected model stream only before any content is exposed.
use super::request_identity::RequestIdentity;
use crate::performance::{AttemptBudget, AttemptCounter, RequestFailure};
use anyhow::Result;
use futures::{Stream, StreamExt, TryStreamExt};
use serde_json::Value;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

/// Maximum idle time allowed between consecutive chunks once a response stream
/// has started emitting content. Prevents hanging for 5+ minutes when an
/// upstream proxy stalls before sending the terminal completion event.
const STREAM_CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

#[cfg(test)]
tokio::task_local! { static TEST_STREAM_IDLE: Duration; }

fn stream_idle() -> Duration {
    #[cfg(test)]
    if let Ok(idle) = TEST_STREAM_IDLE.try_with(|idle| *idle) {
        return idle;
    }
    STREAM_CHUNK_IDLE_TIMEOUT
}

/// One decoded response stream, already normalized to SSE text.
pub(super) type DecodedStream = Pin<Box<dyn Stream<Item = Result<String>> + Send>>;

/// Per-attempt read guard. The retry layer arms it when content is exposed;
/// the decoder can then consume any number of body chunks without yielding SSE.
#[derive(Clone, Default)]
pub(super) struct BodyIdle(Arc<AtomicBool>);

impl BodyIdle {
    pub(super) fn bytes(
        self,
        response: reqwest::Response,
    ) -> impl Stream<Item = Result<bytes::Bytes>> {
        async_stream::try_stream! {
            let mut bytes = response.bytes_stream().try_filter(|b| futures::future::ready(!b.is_empty()));
            let idle = stream_idle();
            loop {
                let read = bytes.try_next();
                let next = if self.0.load(Ordering::Relaxed) {
                    tokio::time::timeout(idle, read).await
                        .map_err(|_| RequestFailure::stream_idle_timeout(idle, None, None, true))??
                } else {
                    read.await?
                };
                let Some(part) = next else { break; };
                yield part;
            }
        }
    }
}

/// One HTTP attempt. The future owns everything it needs, so an opener can be
/// invoked again without borrowing its closure across an await.
pub(super) type OpenFuture = Pin<Box<dyn Future<Output = Result<reqwest::Response>> + Send>>;

/// A decoder saw data it must not duplicate, so a body failure is final for
/// this request. The original transport error stays in the chain, so the
/// structured failure keeps its real classification and cause.
#[derive(Debug)]
pub(super) struct NoReplay {
    error: anyhow::Error,
    /// The decoder had already seen the provider's terminal marker.
    terminal: bool,
}

impl NoReplay {
    /// The body stopped after the decoder latched the provider's terminal
    /// marker. The observation is independent of the timeout classification.
    pub(super) fn with_terminal_marker(error: anyhow::Error, terminal: bool) -> Self {
        Self { error, terminal }
    }

    pub(super) fn terminal_marker(&self) -> bool {
        self.terminal
    }
}

impl std::fmt::Display for NoReplay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("provider stream ended after data that cannot be replayed")
    }
}

impl std::error::Error for NoReplay {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// A transient in-stream provider error (e.g. `server_is_overloaded` or
/// `rate_limit_exceeded`) received before any content was emitted, optionally
/// carrying a server-specified `Retry-After` delay.
#[derive(Debug)]
pub(super) struct RetryableStreamError {
    pub detail: String,
    pub retry_after: Option<Duration>,
}

impl std::fmt::Display for RetryableStreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Provider stream error: {}", self.detail)
    }
}

impl std::error::Error for RetryableStreamError {}

fn parse_retry_after_ms(headers: &Value) -> Option<Duration> {
    let parse_num = |value: &Value| -> Option<f64> {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            .filter(|v| v.is_finite() && *v > 0.0)
    };
    if let Some(ms) = headers.get("retry-after-ms").and_then(parse_num) {
        return Some(Duration::from_millis(ms.ceil() as u64));
    }
    if let Some(secs) = headers.get("retry-after").and_then(parse_num) {
        return Some(Duration::from_secs_f64(secs));
    }
    None
}

/// Classifies a raw SSE error payload as retryable before content starts.
pub(super) fn transient_stream_error(payload: &Value) -> Option<RetryableStreamError> {
    let retry_after = payload
        .get("headers")
        .and_then(parse_retry_after_ms)
        .or_else(|| parse_retry_after_ms(payload));
    let code = payload["code"].as_str().unwrap_or_default().to_ascii_lowercase();
    let kind = payload["type"].as_str().unwrap_or_default().to_ascii_lowercase();
    let transient = retry_after.is_some()
        || matches!(
            code.as_str(),
            "server_is_overloaded"
                | "overloaded"
                | "rate_limit_exceeded"
                | "service_unavailable"
                | "server_error"
                | "internal_error"
                | "timeout"
        )
        || matches!(
            kind.as_str(),
            "service_unavailable_error"
                | "overloaded_error"
                | "rate_limit_error"
                | "server_error"
        );
    transient.then(|| RetryableStreamError {
        detail: payload.to_string(),
        retry_after,
    })
}

async fn send<O>(
    open: &mut O,
    identity: &RequestIdentity,
    budget: &AttemptBudget,
    attempts: &AttemptCounter,
) -> Result<reqwest::Response>
where
    O: FnMut(&RequestIdentity) -> OpenFuture,
{
    let result = crate::performance::retry_with_backoff_budget(
        || {
            // Building the future is synchronous and owns its own state; the
            // mutable borrow of the opener ends before the attempt is awaited.
            let response = open(identity);
            async move {
                // A status belongs to the attempt that is about to start; an
                // older response must not label a connection that never opened.
                attempts.clear_status();
                let response = response.await?;
                // The status of the attempt that produced this response stays
                // known, so a stream ending without a completion marker can
                // report it.
                attempts.set_status(response.status().as_u16());
                Ok(response)
            }
        },
        budget,
    )
    .await;
    // Record what the server really saw, including the failing attempt.
    attempts.set_attempts(budget.used());
    result
}

/// Retry one model request under the configured attempt budget.
///
/// `open` performs exactly one HTTP exchange. `decode` turns one response into
/// normalized SSE text and resets its parser state for every call. Send retries
/// and pre-content body retries draw from the same budget, so the configured
/// maximum is never multiplied. Empty handshakes are withheld so a retry cannot
/// duplicate observable content.
pub(super) async fn attempts<O, D>(
    identity: RequestIdentity,
    open: O,
    decode: D,
) -> Result<(DecodedStream, AttemptCounter)>
where
    O: FnMut(&RequestIdentity) -> OpenFuture + Send + 'static,
    D: Fn(reqwest::Response, BodyIdle) -> DecodedStream + Send + 'static,
{
    attempts_with_budget(identity, open, decode, AttemptBudget::configured()).await
}

/// Retry one model request under a caller-supplied attempt budget.
///
/// The supplied budget is the authority for both the send retries and the
/// pre-content body retries. A single-attempt budget therefore performs exactly
/// one physical POST: no send retry and no pre-content reopen. Redirects and
/// reqwest's internal retries are the opener client's responsibility.
pub(super) async fn attempts_with_budget<O, D>(
    identity: RequestIdentity,
    mut open: O,
    decode: D,
    mut budget: AttemptBudget,
) -> Result<(DecodedStream, AttemptCounter)>
where
    O: FnMut(&RequestIdentity) -> OpenFuture + Send + 'static,
    D: Fn(reqwest::Response, BodyIdle) -> DecodedStream + Send + 'static,
{
    budget.id = identity.id().to_owned();
    let attempts = AttemptCounter::default();
    let first = send(&mut open, &identity, &budget, &attempts).await?;
    let counter = attempts.clone();
    let total = budget.max();
    let stream = Box::pin(async_stream::try_stream! {
        let mut next = Some(first);
        for attempt in 0..total {
            let response = next.take().expect("attempt response");
            let target_url = Some(crate::performance::sanitize_url(response.url()));
            let idle = BodyIdle::default();
            let stream = decode(response, idle.clone());
            futures::pin_mut!(stream);
            let mut pending = String::new();
            let mut unparsed = String::new();
            let mut exposed = false;
            let mut failure = None;
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(error) => { failure = Some(error); break; }
                };
                if exposed {
                    yield chunk;
                    continue;
                }
                pending.push_str(&chunk);
                unparsed.push_str(&chunk);
                let parsed = crate::streaming::sse_parser::consume_sse_payloads(&unparsed);
                unparsed = parsed.remainder;
                // Unknown events, completion, errors and any content commit the stream.
                if unparsed.len() > 65_536 || parsed.payloads.iter().any(|event| !empty_prelude(event)) {
                    exposed = true;
                    idle.0.store(true, Ordering::Relaxed);
                    unparsed.clear();
                    yield std::mem::take(&mut pending);
                } else if pending.len() > 65_536 {
                    // Bound buffering without treating a long run of metadata as content.
                    // Forward only complete frames: a retry starts at a fresh frame boundary.
                    let end = pending.rfind("\n\n").map(|i| i + 2).into_iter()
                        .chain(pending.rfind("\n\r\n").map(|i| i + 3)).max().unwrap_or(0);
                    if end != 0 {
                        let remainder = pending.split_off(end);
                        yield std::mem::replace(&mut pending, remainder);
                    }
                }
            }
            let retryable_stream = failure
                .as_ref()
                .and_then(|error| error.downcast_ref::<RetryableStreamError>());
            let transport_failure = failure.as_ref().is_none_or(|error| {
                retryable_stream.is_some()
                    || error
                        .downcast_ref::<reqwest::Error>()
                        .is_some_and(|http| {
                            http.is_body()
                                || http.is_decode()
                                || http.is_timeout()
                                || http.is_connect()
                        })
            });
            // A decoder that already withheld data refuses a retry regardless
            // of what the transport error alone would allow.
            let no_replay = failure.as_ref().is_some_and(|error| {
                error
                    .chain()
                    .any(|cause| cause.downcast_ref::<NoReplay>().is_some())
            });
            // The decoder's raw terminal observation survives a later body stop,
            // independently of the timeout classification.
            let terminal = failure.as_ref().is_some_and(|error| {
                error.chain().any(|cause| {
                    cause
                        .downcast_ref::<NoReplay>()
                        .is_some_and(NoReplay::terminal_marker)
                })
            });
            // A partial event is not proof of an empty response; preserve it unmodified.
            if no_replay || exposed || partial_sse_data(unparsed.as_bytes()) || !transport_failure {
                if !pending.is_empty() { yield pending; }
                if let Some(ref error) = failure {
                    let detail = RequestFailure::stream(error, Some(budget.used()), attempts.status(), exposed)
                        .with_terminal_marker(terminal)
                        .with_endpoint(target_url.clone(), None);
                    crate::performance::retry_events::emit(&budget, "stream_failed", Some(detail.as_json()), None, false, None).await;
                    Err(anyhow::Error::new(detail))?;
                }
                break;
            }
            if attempt + 1 == total || budget.remaining() == 0 {
                if !pending.is_empty() { yield pending; }
                let detail = match &failure {
                    Some(error) => RequestFailure::stream(error, Some(budget.used()), attempts.status(), false)
                        .with_terminal_marker(terminal)
                        .with_endpoint(target_url.clone(), None),
                    None => RequestFailure::stream_exhausted(budget.used(), attempts.status())
                        .with_endpoint(target_url.clone(), None),
                };
                crate::performance::retry_events::emit(&budget, "stream_failed", Some(detail.as_json()), None, false, None).await;
                Err(anyhow::Error::new(detail))?;
            }
            let retry_after = retryable_stream.and_then(|error| error.retry_after);
            let delay = crate::performance::retry_events::delay(budget.used(), retry_after);
            let detail = match &failure {
                Some(error) => RequestFailure::stream(error, Some(budget.used()), attempts.status(), false)
                    .with_endpoint(target_url.clone(), None),
                None => RequestFailure::stream_exhausted(budget.used(), attempts.status())
                    .with_endpoint(target_url.clone(), None),
            };
            crate::performance::retry_events::emit(&budget, "retry_wait", Some(detail.as_json()), Some(delay), retry_after.is_some(), None).await;
            // Dropping the consumer cancels this delay and the next attempt.
            tokio::time::sleep(delay).await;
            next = Some(send(&mut open, &identity, &budget, &attempts).await?);
        }
    });
    Ok((stream, counter))
}

/// Custom OpenAI-compatible request builder entry.
///
/// Send retries and pre-content stream retries share one attempt budget, so a
/// model request never exceeds `1 + http.max_retries` HTTP attempts in total.
pub(super) async fn response(
    request: reqwest::RequestBuilder,
    identity: RequestIdentity,
    options: super::request_options::RequestOptions,
    provider: super::provider_manager::ResolvedProvider,
    api: &'static str,
) -> Result<(DecodedStream, AttemptCounter)> {
    attempts(
        identity,
        builder_opener(request, options, provider, api),
        |response, idle| Box::pin(super::utf8_stream::response(response, idle)),
    )
    .await
}

/// Same custom request, but the caller owns the attempt budget. A
/// single-attempt budget performs one physical POST even for a retryable
/// status, a header failure or a pre-content body timeout.
pub(super) async fn response_with_budget(
    request: reqwest::RequestBuilder,
    identity: RequestIdentity,
    options: super::request_options::RequestOptions,
    provider: super::provider_manager::ResolvedProvider,
    api: &'static str,
    budget: AttemptBudget,
) -> Result<(DecodedStream, AttemptCounter)> {
    attempts_with_budget(
        identity,
        builder_opener(request, options, provider, api),
        |response, idle| Box::pin(super::utf8_stream::response(response, idle)),
        budget,
    )
    .await
}

fn builder_opener(
    request: reqwest::RequestBuilder,
    options: super::request_options::RequestOptions,
    provider: super::provider_manager::ResolvedProvider,
    api: &'static str,
) -> impl FnMut(&RequestIdentity) -> OpenFuture + Send + 'static {
    move |identity: &RequestIdentity| -> OpenFuture {
        let request = request.try_clone();
        let options = options.clone();
        let provider = provider.clone();
        let headers = identity.headers();
        Box::pin(async move {
            let request =
                request.ok_or_else(|| anyhow::anyhow!("Model request cannot be replayed"))?;
            let response = crate::performance::checked_response(
                super::request_recording::send(
                    request.headers(headers),
                    &options,
                    &provider,
                    api,
                    true,
                )
                .await?,
            )
            .await?;
            Ok(response)
        })
    }
}

/// A split keep-alive comment or event header has no data to replay. An
/// unfinished data line (or unrecognized framing) still needs the raw guard.
pub(super) fn partial_sse_data(frame: &[u8]) -> bool {
    frame.split(|&b| b == b'\n').any(|line| {
        !line.iter().all(u8::is_ascii_whitespace)
            && !line.starts_with(b":")
            && !line.starts_with(b"event:")
            && !line.starts_with(b"id:")
            && !line.starts_with(b"retry:")
    })
}

pub(super) fn empty_prelude(payload: &str) -> bool {
    serde_json::from_str::<Value>(payload)
        .map(|event| empty_prelude_value(&event))
        .unwrap_or(false)
}

/// The same rules for a parsed event. Decoders classify raw provider data with
/// this before normalization can drop or rewrite it.
pub(super) fn empty_prelude_value(event: &Value) -> bool {
    let empty_list = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
    let empty_text = |v: &Value| v.is_null() || v == "";
    if !event["error"].is_null()
        || !event["provider_content"].is_null()
        || event["response_content_started"] == true
    {
        return false;
    }
    match event["type"].as_str() {
        Some("ping") => true,
        Some("response.created" | "response.in_progress") => event["response"]["output"]
            .as_array()
            .is_none_or(Vec::is_empty),
        Some("response.metadata") => true,
        Some("response.output_item.added") => {
            let item = &event["item"];
            match item["type"].as_str() {
                Some("message") => empty_list(&item["content"]),
                Some("reasoning") => {
                    empty_list(&item["summary"])
                        && empty_list(&item["content"])
                        && empty_text(&item["encrypted_content"])
                }
                _ => false, // In particular, a function_call starts a tool delta.
            }
        }
        Some("response.content_part.added" | "response.reasoning_summary_part.added") => {
            let part = &event["part"];
            matches!(
                part["type"].as_str(),
                Some("output_text" | "reasoning_text" | "summary_text")
            ) && empty_text(&part["text"])
                && empty_list(&part["annotations"])
        }
        Some(
            "response.output_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta",
        ) => empty_text(&event["delta"]),
        Some("message_start") => {
            let message = &event["message"];
            message.is_object()
                && empty_list(&message["content"])
                && message["stop_reason"].is_null()
        }
        Some("content_block_start") => {
            let block = &event["content_block"];
            matches!(block["type"].as_str(), Some("text" | "thinking"))
                && ["text", "thinking", "signature"]
                    .iter()
                    .all(|key| block[*key].is_null() || block[*key] == "")
        }
        Some("content_block_delta") => {
            let delta = &event["delta"];
            match delta["type"].as_str() {
                Some("text_delta") => empty_text(&delta["text"]),
                Some("thinking_delta") => empty_text(&delta["thinking"]),
                Some("signature_delta") => empty_text(&delta["signature"]),
                Some("input_json_delta") => empty_text(&delta["partial_json"]),
                _ => false,
            }
        }
        Some("content_block_stop") => true, // Content/tool starts already commit their block.
        None => event["choices"].as_array().is_some_and(|choices| {
            event["usage"]["completion_tokens"].as_u64().unwrap_or(0) == 0
                && choices.iter().all(|choice| {
                    choice["finish_reason"].is_null()
                        && choice["delta"].as_object().is_some_and(|delta| {
                            delta.iter().all(|(key, value)| match key.as_str() {
                                "role" => value == "assistant" || value.is_null(),
                                "content" => empty_text(value) || empty_list(value),
                                "reasoning_content" | "reasoning" | "refusal" => empty_text(value),
                                "tool_calls" => empty_list(value),
                                "function_call" => value.is_null(),
                                _ => false,
                            })
                        })
                })
        }),
        _ => false,
    }
}

#[cfg(test)]
#[path = "tests/stream_retry_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/stream_idle_tests.rs"]
mod idle_tests;

#[cfg(test)]
#[path = "tests/stream_retry_tls_tests.rs"]
mod tls_tests;
