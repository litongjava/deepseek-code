//! A single local Responses endpoint for both real dcl and the engine tests.
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::tungstenite::{
    handshake::server::{Request, Response},
    Message,
};

#[derive(Clone, Debug)]
pub struct Send {
    pub socket: Option<usize>,
    pub body: Value,
    pub bytes: usize,
}

#[derive(Default)]
pub struct Log {
    pub gets: Vec<axum::http::HeaderMap>,
    pub sends: Vec<Send>,
    pub pongs: usize,
    pub closed: usize,
}

pub struct Server {
    pub base: String,
    pub log: Arc<Mutex<Log>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn completed(id: &str, output: Value) -> Value {
    json!({"type":"response.completed","response":{"id":id,"model":"gpt-5.4","status":"completed",
        "usage":{"input_tokens":100,"output_tokens":7,"total_tokens":107,"input_tokens_details":{"cached_tokens":80}},"output":output}})
}

pub fn tool(index: usize) -> Vec<Value> {
    let id = format!("resp_{index}");
    let reasoning = json!({"type":"reasoning","id":format!("rs_{index}"),"summary":[],"encrypted_content":format!("opaque_{index}")});
    let call = json!({"type":"function_call","id":format!("fc_{index}"),"status":"completed",
        "call_id":format!("call_{index}"),"name":"Read","arguments":format!(r#"{{"file_path":"proof{index}.txt"}}"#)});
    vec![
        json!({"type":"response.created","response":{"id":id,"output":[]}}),
        json!({"type":"response.output_item.done","item":reasoning,"output_index":0}),
        json!({"type":"response.output_item.done","item":call,"output_index":1}),
        completed(&id, json!([reasoning, call])),
    ]
}

pub fn answer() -> Vec<Value> {
    vec![
        json!({"type":"response.output_text.delta","delta":"FINAL_ANSWER"}),
        completed(
            "resp_final",
            json!([{"type":"message","id":"msg_final","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"FINAL_ANSWER","annotations":[]}]}]),
        ),
    ]
}

type Script = Arc<Mutex<VecDeque<Vec<Value>>>>;

impl Server {
    pub async fn start(reject: Option<u16>, steps: Vec<Vec<Value>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Log::default()));
        let state = log.clone();
        let steps: Script = Arc::new(Mutex::new(steps.into()));
        let task = tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let log = state.clone();
                let steps = steps.clone();
                tokio::spawn(async move {
                    let mut first = [0];
                    if tcp.peek(&mut first).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if first[0] == b'P' {
                        http(tcp, log, steps).await.unwrap();
                        return;
                    }
                    if let Some(status) = reject {
                        log.lock().unwrap().gets.push(Default::default());
                        if status != 0 {
                            read_head(&mut tcp).await.unwrap();
                            let response = format!("HTTP/1.1 {status} Rejected\r\nRetry-After: 3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            tcp.write_all(response.as_bytes()).await.unwrap();
                        }
                        return;
                    }
                    let mut index = 0;
                    let mut socket = tokio_tungstenite::accept_hdr_async(
                        tcp,
                        |req: &Request, response: Response| {
                            assert_eq!(req.uri().path(), "/v1/responses");
                            let mut log = log.lock().unwrap();
                            log.gets.push(req.headers().clone());
                            index = log.gets.len();
                            Ok(response)
                        },
                    )
                    .await
                    .unwrap();
                    'requests: while let Some(Ok(Message::Text(text))) = socket.next().await {
                        log.lock().unwrap().sends.push(Send {
                            socket: Some(index),
                            body: serde_json::from_str(&text).unwrap(),
                            bytes: text.len(),
                        });
                        let step = steps
                            .lock()
                            .unwrap()
                            .pop_front()
                            .expect("unexpected WS request");
                        for event in step {
                            match event.as_str() {
                                Some("close") => {
                                    let _ = socket.close(None).await;
                                    break 'requests;
                                }
                                Some("ping") => {
                                    socket.send(Message::Ping(vec![42])).await.unwrap();
                                    assert_eq!(
                                        socket.next().await.unwrap().unwrap(),
                                        Message::Pong(vec![42])
                                    );
                                    log.lock().unwrap().pongs += 1;
                                }
                                _ => {
                                    if socket.send(Message::Text(event.to_string())).await.is_err()
                                    {
                                        break 'requests;
                                    }
                                }
                            }
                        }
                    }
                    log.lock().unwrap().closed += 1;
                });
            }
        });
        Self { base, log, task }
    }
}

async fn read_head(tcp: &mut TcpStream) -> std::io::Result<(String, BufReader<&mut TcpStream>)> {
    let mut reader = BufReader::new(tcp);
    let mut head = String::new();
    loop {
        let n = reader.read_line(&mut head).await?;
        if n <= 2 {
            return Ok((head, reader));
        }
    }
}

async fn http(mut tcp: TcpStream, log: Arc<Mutex<Log>>, steps: Script) -> std::io::Result<()> {
    let (head, mut reader) = read_head(&mut tcp).await?;
    assert!(
        head.starts_with("POST /v1/responses ")
            || head.starts_with("POST http://127.0.0.1:1/v1/responses ")
    );
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .unwrap()
        .1
        .trim()
        .parse::<usize>()
        .unwrap();
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    log.lock().unwrap().sends.push(Send {
        socket: None,
        body,
        bytes: length,
    });
    let step = steps.lock().unwrap().pop_front().expect("unexpected POST");
    let sse = step
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect::<String>();
    let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",sse.len());
    tokio::time::timeout(Duration::from_secs(10), tcp.write_all(response.as_bytes())).await?
}
