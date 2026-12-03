//! Loopback TLS stand-in for the Anthropic Messages API. Every request is
//! counted when its headers arrive, before the body is read, so a request that
//! the client aborts still counts.
//!
//! The reply is derived from the request: a user text carrying
//! `[call-tool:<name>:<json>]` or `[call-two:<name>:<json>]` is answered with
//! tool_use blocks, a request that carries tool_result blocks with a closing
//! text, anything else with a plain reply.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivateKeyDer},
};

#[derive(Debug, Clone)]
pub struct ToolResultSeen {
    pub id: String,
    pub is_error: bool,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Recorded {
    pub tools: Vec<String>,
    pub model: String,
    pub message_count: usize,
    pub tool_results: Vec<ToolResultSeen>,
    pub last_is_tool_result: bool,
    pub last_user_text: String,
}

#[derive(Default)]
struct State {
    requests: Vec<Recorded>,
    other_paths: Vec<String>,
}

pub struct Mock {
    pub addr: SocketAddr,
    pub ca_pem: String,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    pub async fn start() -> Self {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["api.anthropic.com".into()]).unwrap();
        let ca_pem = cert.pem();
        let mut config = ServerConfig::builder_with_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.into()],
            PrivateKeyDer::try_from(signing_key.serialize_der()).unwrap(),
        )
        .unwrap();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (acceptor, state) = (acceptor.clone(), Arc::clone(&shared));
                tokio::spawn(async move {
                    if let Ok(tls) = acceptor.accept(tcp).await {
                        let _ = serve(tls, &state).await;
                    }
                });
            }
        });
        Self {
            addr,
            ca_pem,
            state,
            task,
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn other_paths(&self) -> Vec<String> {
        self.state.lock().unwrap().other_paths.clone()
    }
}

async fn serve<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    state: &Mutex<State>,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let request_line = head.lines().next().unwrap_or_default().to_owned();
    let path = request_line
        .split(' ')
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let is_messages = request_line.starts_with("POST ")
        && path
            .split('?')
            .next()
            .is_some_and(|p| p.ends_with("/v1/messages"));
    let ordinal = if is_messages {
        // Count before reading the body.
        let mut state = state.lock().unwrap();
        state.requests.push(Recorded {
            tools: Vec::new(),
            model: String::new(),
            message_count: 0,
            tool_results: Vec::new(),
            last_is_tool_result: false,
            last_user_text: String::new(),
        });
        state.requests.len()
    } else {
        state.lock().unwrap().other_paths.push(request_line.clone());
        0
    };
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    if !is_messages {
        // Organisation settings and policy limits: an account without any gets 404.
        let status = if path.starts_with("/api/claude_code/") {
            "404 Not Found"
        } else {
            "200 OK"
        };
        return respond_json(&mut stream, status, "{}").await;
    }
    let body: Value = serde_json::from_slice(&buffer[head_end..]).unwrap_or(Value::Null);
    let recorded = describe(&body);
    let reply = plan_reply(&recorded);
    state.lock().unwrap().requests[ordinal - 1] = recorded;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n")
        .await?;
    stream
        .write_all(sse(&body, ordinal, &reply).as_bytes())
        .await?;
    stream.shutdown().await
}

async fn respond_json<S: AsyncWriteExt + Unpin>(
    stream: &mut S,
    status: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

fn block_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn describe(body: &Value) -> Recorded {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let mut tool_results = Vec::new();
    for message in &messages {
        for block in message["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_result" {
                tool_results.push(ToolResultSeen {
                    id: block["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                    is_error: block["is_error"].as_bool().unwrap_or(false),
                    text: block_text(&block["content"]),
                });
            }
        }
    }
    let last_is_tool_result = messages.last().is_some_and(|m| {
        m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|b| b["type"] == "tool_result")
    });
    let last_user_text = messages
        .iter()
        .rev()
        .find(|m| m["role"] == "user")
        .map(|m| block_text(&m["content"]))
        .unwrap_or_default();
    Recorded {
        tools: body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect(),
        model: body["model"].as_str().unwrap_or_default().to_owned(),
        message_count: messages.len(),
        tool_results,
        last_is_tool_result,
        last_user_text,
    }
}

enum Reply {
    Text(String),
    Tools(Vec<(String, Value)>),
}

fn plan_reply(request: &Recorded) -> Reply {
    let marker = |tag: &str| {
        let start = request.last_user_text.find(&format!("[{tag}:"))?;
        let rest = &request.last_user_text[start + tag.len() + 2..];
        let (name, rest) = rest.split_once(':')?;
        let end = rest.find(']')?;
        Some((
            name.to_owned(),
            serde_json::from_str::<Value>(&rest[..end]).ok()?,
        ))
    };
    if !request.last_is_tool_result {
        if let Some((name, input)) = marker("call-tool") {
            return Reply::Tools(vec![(name, input)]);
        }
        if let Some((name, input)) = marker("call-two") {
            return Reply::Tools(vec![(name.clone(), input.clone()), (name, input)]);
        }
    }
    Reply::Text(if !request.last_is_tool_result {
        format!("Mock reply to message {}", request.message_count)
    } else {
        "Mock done after tool results".to_owned()
    })
}

fn sse(body: &Value, ordinal: usize, reply: &Reply) -> String {
    let mut out = String::new();
    let mut send = |event: &str, data: Value| {
        out.push_str(&format!("event: {event}\ndata: {data}\n\n"));
    };
    let model = body["model"].as_str().unwrap_or("mock");
    send(
        "message_start",
        json!({"type":"message_start","message":{"id":format!("msg_mock_{ordinal}"),"type":"message","role":"assistant","model":model,
            "content":[],"stop_reason":null,"stop_sequence":null,
            "usage":{"input_tokens":20,"output_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}),
    );
    match reply {
        Reply::Text(text) => {
            send(
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            );
            send(
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            );
            send(
                "content_block_stop",
                json!({"type":"content_block_stop","index":0}),
            );
        }
        Reply::Tools(calls) => {
            for (index, (name, input)) in calls.iter().enumerate() {
                let id = format!("toolu_mock{ordinal}{}", (b'a' + index as u8) as char);
                send(
                    "content_block_start",
                    json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":format!("mcp__evorch__{name}"),"input":{}}}),
                );
                send(
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}),
                );
                send(
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":index}),
                );
            }
        }
    }
    let stop = if matches!(reply, Reply::Tools(_)) {
        "tool_use"
    } else {
        "end_turn"
    };
    send(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":4}}),
    );
    send("message_stop", json!({"type":"message_stop"}));
    out
}
