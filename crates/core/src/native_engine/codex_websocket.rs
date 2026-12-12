//! Responses WebSockets v2. Only the opener knows about the upgrade: downstream
//! sees an ordinary checked HTTP response and the existing Responses SSE events.
use super::{
    provider_manager::ResolvedProvider, request_options::RequestOptions, request_recording::Attempt,
};
use anyhow::Result;
use futures::{SinkExt, StreamExt};
use reqwest::{header, Request, Response, ResponseBuilderExt, Url};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::oneshot, time::timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Error, Message},
    MaybeTlsStream, WebSocketStream,
};

pub(super) const MAX_MESSAGE: usize = 64 * 1024 * 1024;
const KEEP_ALIVE: Duration = Duration::from_secs(300);
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Clone)]
pub(super) struct Framed;

struct Previous {
    body: Value,
    id: String,
    output: Vec<Value>,
}

impl Previous {
    fn delta<'a>(&self, next: &'a Value) -> std::result::Result<&'a [Value], &'static str> {
        let old = self.body.as_object().ok_or("invalid_body")?;
        let new = next.as_object().ok_or("invalid_body")?;
        for key in old.keys().chain(new.keys()) {
            if key != "input" && old.get(key) != new.get(key) {
                return Err(match key.as_str() {
                    "tools" => "tools_changed",
                    "instructions" => "instructions_changed",
                    _ => "properties_changed",
                });
            }
        }
        let before = self.body["input"].as_array().ok_or("invalid_input")?;
        let input = next["input"].as_array().ok_or("invalid_input")?;
        let rest = input
            .strip_prefix(before.as_slice())
            .ok_or("input_changed")?;
        if rest.len() < self.output.len()
            || !self
                .output
                .iter()
                .zip(rest)
                .all(|(item, replay)| same_output(item, replay))
        {
            return Err("output_changed");
        }
        Ok(&rest[self.output.len()..])
    }
}

/// Borrow the unchanged properties (including large tool definitions) and the
/// input slice. Neither a delta nor a reset needs a second copy of the history.
#[derive(serde::Serialize)]
struct Create<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    properties: std::collections::BTreeMap<&'a str, &'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    input: &'a [Value],
}

impl<'a> Create<'a> {
    fn new(
        body: &'a Value,
        previous: Option<&'a Previous>,
        reason: &'static str,
    ) -> (Self, Option<&'static str>) {
        let properties = body
            .as_object()
            .unwrap()
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "stream" | "input" | "type" | "previous_response_id"
                )
            })
            .map(|(k, value)| (k.as_str(), value))
            .collect();
        let (input, previous_response_id, full_reason) = match previous
            .ok_or(reason)
            .and_then(|prev| prev.delta(body).map(|delta| (delta, prev.id.as_str())))
        {
            Ok((delta, id)) => (delta, Some(id), None),
            Err(why) => (
                body["input"].as_array().unwrap().as_slice(),
                None,
                Some(why),
            ),
        };
        (
            Self {
                kind: "response.create",
                properties,
                previous_response_id,
                input,
            },
            full_reason,
        )
    }
}

fn same_output(item: &Value, replay: &Value) -> bool {
    if item == replay {
        return true;
    }
    // A rebuilt generic tool row can omit the server's item id and completed
    // marker. Never ignore a different id, call_id, argument string, opaque
    // reasoning, or an unknown field. Native replay normally needs no changes.
    if item["type"] != "function_call" || !item["call_id"].is_string() {
        return false;
    }
    let mut normalized = item.clone();
    let fields = normalized.as_object_mut().unwrap();
    if replay.get("id").is_none() {
        fields.remove("id");
    }
    if replay.get("status").is_none() && item["status"] == "completed" {
        fields.remove("status");
    }
    &normalized == replay
}

struct Connection {
    socket: Socket,
    previous: Option<Previous>,
}

#[derive(PartialEq, Eq)]
struct Key {
    url: Url,
    provider: String,
    model: String,
    credential: [u8; 32],
    generation: Option<u64>,
}

impl Key {
    fn new(request: &Request, provider: &ResolvedProvider) -> Self {
        let mut hash = Sha256::new();
        for name in [
            "authorization",
            "chatgpt-account-id",
            "cf-aig-authorization",
            "api-key",
        ] {
            if let Some(value) = request.headers().get(name) {
                hash.update(name);
                hash.update(value.as_bytes());
                hash.update([0]);
            }
        }
        Self {
            url: request.url().clone(),
            provider: provider.provider.id.clone(),
            model: provider.model.id.clone(),
            credential: hash.finalize().into(),
            generation: provider.binding_snapshot().map(|state| state.generation),
        }
    }
}

type Checkout = oneshot::Sender<oneshot::Sender<Connection>>;

#[derive(Default)]
struct Session {
    http: HashSet<Url>,
    idle: Option<(Key, Checkout)>,
}

/// Owned by the live CLI binding (or the request options for an unbound
/// executor). An idle task owns no pool reference: dropping the last session
/// handle drops its checkout sender and immediately wakes that task.
#[derive(Default)]
pub(super) struct Pool {
    sessions: Mutex<HashMap<String, Session>>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CodexPool")
    }
}

pub(super) struct Turn(Arc<Pool>, Option<String>);

impl Turn {
    pub(super) fn new(options: &RequestOptions) -> Self {
        Self(options.codex_pool.clone(), options.session_id.clone())
    }

    pub(super) fn completed(&mut self) {
        self.1 = None;
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        // During a model read the response owns the socket. A cancellation
        // during a tool instead has to discard the already parked connection.
        if let Some(id) = &self.1 {
            if let Some(session) = self.0.sessions.lock().unwrap().get_mut(id) {
                session.idle = None;
            }
        }
    }
}

impl Pool {
    pub(super) fn end(&self, id: &str) {
        self.sessions.lock().unwrap().remove(id);
    }

    fn park(&self, id: String, key: Key, mut connection: Connection) {
        let (tx, mut checkout) = oneshot::channel::<oneshot::Sender<Connection>>();
        let mut sessions = self.sessions.lock().unwrap();
        let Some(session) = sessions.get_mut(&id) else {
            return;
        };
        if session.http.contains(&key.url) {
            return;
        }
        session.idle = Some((key, tx));
        let expires = tokio::time::Instant::now() + KEEP_ALIVE;
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(expires) => break,
                    result = &mut checkout => {
                        if let Ok(reply) = result {
                            let _ = reply.send(connection);
                            return;
                        }
                        break;
                    }
                    frame = connection.socket.next() => match frame {
                        Some(Ok(Message::Ping(_))) => {
                            if connection.socket.flush().await.is_err() { return; }
                        }
                        Some(Ok(Message::Pong(_))) => (),
                        _ => break, // A closed or unsolicited stream is not reusable.
                    }
                }
            }
            let _ = connection.socket.close(None).await;
        });
    }
}

fn force_http(options: &RequestOptions) -> bool {
    match std::env::var("DEEPSEEK_CODE_CODEX_TRANSPORT")
        .unwrap_or_default()
        .trim()
    {
        "http" => true,
        "auto" => false,
        _ => options
            .settings_root
            .as_ref()
            .map(|root| {
                crate::data_layout::DataLayout::from_root(root).config_file("settings.json")
            })
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|settings| settings["codexTransport"] == "http"),
    }
}

enum Open {
    Connected(Box<Connection>),
    Rejected(Response),
    Fallback,
}

async fn connect(request: &Request, idle: Duration) -> Open {
    let mut url = request.url().clone();
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    if url.set_scheme(scheme).is_err() {
        return Open::Fallback;
    }
    let Ok(mut upgrade) = url.as_str().into_client_request() else {
        return Open::Fallback;
    };
    for (name, value) in request.headers() {
        if !matches!(
            name.as_str(),
            "host" | "content-length" | "content-type" | "accept-encoding" | "openai-beta"
        ) {
            upgrade.headers_mut().insert(name, value.clone());
        }
    }
    upgrade.headers_mut().insert(
        "openai-beta",
        header::HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    let config = WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE),
        max_frame_size: Some(MAX_MESSAGE),
        ..Default::default()
    };
    let handshake = connect_async_with_config(upgrade, Some(config), true);
    match timeout(idle.min(Duration::from_secs(10)), handshake).await {
        Ok(Ok((socket, _))) => Open::Connected(Box::new(Connection {
            socket,
            previous: None,
        })),
        Ok(Err(Error::Http(response))) if matches!(response.status().as_u16(), 401 | 403 | 429) => {
            let (parts, body) = response.into_parts();
            let mut builder = axum::http::Response::builder()
                .status(parts.status)
                .url(request.url().clone());
            *builder.headers_mut().unwrap() = parts.headers;
            Open::Rejected(builder.body(body.unwrap_or_default()).unwrap().into())
        }
        _ => Open::Fallback,
    }
}

fn error(event: &Value) -> &Value {
    event.get("error").unwrap_or(&event["response"]["error"])
}

fn status(event: &Value) -> Option<u16> {
    [
        event.get("status"),
        error(event).get("status"),
        event.get("status_code"),
    ]
    .into_iter()
    .flatten()
    .find_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok()))
    .filter(|s| (400..600).contains(s))
}

pub(super) fn stream_failure(event: &Value) -> crate::performance::RequestFailure {
    crate::performance::RequestFailure::remote_event(error(event), None, status(event), true)
}

fn rejected(url: &Url, event: &Value, status: u16) -> Response {
    let mut builder = axum::http::Response::builder()
        .url(url.clone())
        .status(status)
        .header(header::CONTENT_TYPE, "application/json");
    let retry = [&error(event)["headers"], &event["headers"]]
        .into_iter()
        .filter_map(Value::as_object)
        .flatten()
        .filter(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .find_map(|(_, value)| {
            let text = value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_u64().map(|n| n.to_string()))?;
            header::HeaderValue::from_str(&text).ok()
        });
    if let Some(retry) = retry {
        builder = builder.header(header::RETRY_AFTER, retry);
    }
    builder
        .body(json!({"error":error(event)}).to_string())
        .unwrap()
        .into()
}

enum Frame {
    Event(Value),
    Heartbeat,
    Closed,
}

async fn read(socket: &mut Socket) -> std::io::Result<Frame> {
    use std::io::Error;
    let Some(frame) = socket.next().await else {
        return Ok(Frame::Closed);
    };
    match frame.map_err(Error::other)? {
        Message::Ping(_) => {
            // Tungstenite queued the matching Pong on read.
            socket.flush().await.map_err(Error::other)?;
            Ok(Frame::Heartbeat)
        }
        Message::Pong(_) => Ok(Frame::Heartbeat),
        Message::Close(_) => {
            let _ = socket.flush().await;
            Ok(Frame::Closed)
        }
        data => serde_json::from_slice(&data.into_data())
            .map(Frame::Event)
            .map_err(|err| Error::new(std::io::ErrorKind::InvalidData, err)),
    }
}

fn framed(event: &Value) -> String {
    format!("data: {event}\n\n")
}

/// Wait through replay-safe metadata so a wrapped status can still become a
/// checked HTTP error. After the first content event the body exclusively owns
/// the connection; dropping that body cannot leave a reader consuming tokens.
pub(super) async fn open(
    request: &Request,
    body: Value,
    options: &RequestOptions,
    provider: &ResolvedProvider,
    mut recording: Option<&mut Attempt>,
) -> Result<Option<Response>> {
    let Some(id) = options.session_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    if body["stream"] != true
        || !body["input"].is_array()
        || body.get("previous_response_id").is_some()
        || options.compact
        || options.suggestion_guard.is_some()
        || !matches!(options.purpose.as_str(), "main" | "subagent")
        || force_http(options)
    {
        return Ok(None);
    }
    let Ok(uri) = request.url().as_str().parse() else {
        return Ok(None);
    };
    if hyper_util::client::proxy::matcher::Matcher::from_system()
        .intercept(&uri)
        .is_some()
    {
        return Ok(None);
    }
    let pool = options.codex_pool.clone();
    let key = Key::new(request, provider);
    let idle = super::model_http::configured_idle()?;
    let parked = {
        let mut sessions = pool.sessions.lock().unwrap();
        let session = sessions.entry(id.into()).or_default();
        if session.http.contains(&key.url) {
            return Ok(None);
        }
        session.idle.take()
    };
    let mut reason = "new_connection";
    let mut reused = None;
    if let Some((old, checkout)) = parked {
        if old == key {
            let (tx, rx) = oneshot::channel();
            if checkout.send(tx).is_ok() {
                reused = rx.await.ok();
            }
        } else {
            reason = "connection_key_changed";
        }
    }
    'send: for retry in 0..=1 {
        crate::foreground::check()?;
        let mut connection = match reused.take() {
            Some(connection) => connection,
            None => match connect(request, idle).await {
                Open::Connected(connection) => *connection,
                Open::Rejected(response) => {
                    if let Some(record) = recording.as_deref_mut() {
                        record.transport("websocket", None, 0, Some("upgrade_rejected"));
                    }
                    return Ok(Some(response));
                }
                Open::Fallback => break,
            },
        };
        let previous = connection.previous.take();
        let (wire, full_reason) = Create::new(&body, previous.as_ref(), reason);
        let text = serde_json::to_string(&wire)?;
        let bytes = text.len();
        provider.ensure_current()?;
        crate::foreground::check()?;
        if !matches!(
            timeout(idle, connection.socket.send(Message::Text(text))).await,
            Ok(Ok(()))
        ) {
            break;
        }
        if let Some(record) = recording.as_deref_mut() {
            record.transport("websocket", wire.previous_response_id, bytes, full_reason);
        }
        drop(wire);
        drop(previous);
        let mut prelude = Vec::new();
        let mut size = 0;
        let first = loop {
            let event = match timeout(idle, read(&mut connection.socket)).await {
                Ok(Ok(Frame::Heartbeat)) => continue,
                Ok(Ok(Frame::Event(event))) => event,
                Ok(Err(err)) if err.kind() == std::io::ErrorKind::InvalidData => {
                    return Err(err.into())
                }
                Ok(Ok(Frame::Closed)) | Ok(Err(_)) if prelude.is_empty() => break 'send,
                _ => break None, // Once an event arrived, normal stream retry rules apply.
            };
            if matches!(event["type"].as_str(), Some("error" | "response.failed")) {
                let code = error(&event)["code"].as_str();
                if retry == 0
                    && matches!(
                        code,
                        Some("previous_response_not_found" | "websocket_connection_limit_reached")
                    )
                {
                    reason = "continuation_reset";
                    continue 'send;
                }
                if let Some(status) = status(&event) {
                    return Ok(Some(rejected(&key.url, &event, status)));
                }
            }
            if !super::stream_retry::empty_prelude_value(&event)
                && event["type"] != "codex.rate_limits"
            {
                break Some(event);
            }
            let frame = framed(&event);
            size += frame.len();
            anyhow::ensure!(
                size <= MAX_MESSAGE,
                "Provider WebSocket prelude exceeds 64 MiB"
            );
            prelude.push(frame);
        };
        return Ok(Some(into_response(
            connection,
            pool,
            id.to_owned(),
            key,
            body,
            prelude,
            first,
            idle,
        )?));
    }
    if let Some(session) = pool.sessions.lock().unwrap().get_mut(id) {
        session.http.insert(key.url);
        session.idle = None;
    }
    Ok(None)
}

fn into_response(
    mut connection: Connection,
    pool: Arc<Pool>,
    id: String,
    key: Key,
    body: Value,
    prelude: Vec<String>,
    first: Option<Value>,
    idle: Duration,
) -> Result<Response> {
    let url = key.url.clone();
    let stream = async_stream::try_stream! {
        for frame in prelude { yield frame; }
        let mut next = first;
        let mut items = Vec::new();
        while let Some(mut event) = next.take() {
            let frame = framed(&event);
            match event["type"].as_str() {
                Some("response.completed") => {
                    let response = &mut event["response"];
                    if let Some(response_id) = response["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned) {
                        let output = response["output"].take();
                        // A server may provide only output_item.done events.
                        // Never infer an empty prefix from a missing output.
                        if output.is_array() || !items.is_empty() {
                            if let Value::Array(output) = output {
                                if !output.is_empty() { items = output; }
                            }
                            connection.previous = Some(Previous { body, id: response_id, output: items });
                        }
                    }
                    yield frame;
                    pool.park(id, key, connection);
                    break;
                }
                Some("error" | "response.failed" | "response.incomplete") => {
                    yield frame;
                    break;
                }
                Some("response.output_item.done") => items.push(event["item"].take()),
                _ => (),
            }
            yield frame;
            loop {
                match timeout(idle, read(&mut connection.socket)).await.map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?? {
                    Frame::Heartbeat => yield ": ping\n\n".to_owned(),
                    Frame::Event(event) => { next = Some(event); break; }
                    Frame::Closed => break,
                }
            }
        }
    };
    let stream = stream.map(|item: std::io::Result<String>| item);
    let response = axum::http::Response::builder()
        .url(url)
        .extension(Framed)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(reqwest::Body::wrap_stream(stream))?;
    Ok(response.into())
}

#[cfg(test)]
mod tests;
