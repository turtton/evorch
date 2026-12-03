//! Versioned frames between the core and the SDK bridge (ADR 0048, decision 1).
//!
//! A frame is a 4-byte big-endian length and one UTF-8 JSON object. The bridge's
//! stdout carries frames and nothing else; a byte stream that is not a frame is a
//! protocol error, never diagnostic text to interpret. Mirrors
//! `sidecars/claude-agent-sdk/frames.mjs`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

pub const PROTOCOL_VERSION: u32 = 1;
/// Keep in sync with `MAX_FRAME_BYTES` in `frames.mjs`.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("bridge frame length {0} is outside 1..={MAX_FRAME_BYTES}")]
    BadLength(u32),
    #[error("bridge pipe ended inside a frame")]
    Truncated,
    #[error("bridge frame is not a known frame")]
    Malformed(#[source] serde_json::Error),
    #[error("bridge pipe failed: {0}")]
    Io(#[from] std::io::Error),
}

/// One tool-result content block in the MCP shape the bridge hands back to the SDK.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

/// A host tool as the SDK sees it: `mcp__evorch__<name>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CliLaunch {
    pub path: String,
    pub library_path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StartFrame {
    pub protocol: u32,
    pub model: String,
    pub system_prompt: String,
    pub catalog: Vec<CatalogTool>,
    pub mcp_timeout_ms: u64,
    pub cli: CliLaunch,
    pub cwd: String,
    pub config_dir: String,
    pub home: String,
    pub tmp_dir: String,
    pub relay_socket: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostFrame {
    Start(Box<StartFrame>),
    Turn {
        turn_id: String,
        text: String,
    },
    ToolResult {
        call_id: String,
        content: Vec<ToolContent>,
        is_error: bool,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Isolation {
    pub interfaces: Vec<String>,
    pub direct: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeFrame {
    Hello {
        protocol: u32,
        bridge: String,
        node: String,
        sdk: String,
        claude_code: String,
        isolation: Isolation,
    },
    Ready {
        ready_ms: u64,
        cli_pid: Option<u32>,
        /// The MCP tool timeout the SDK was configured with.
        mcp_timeout_ms: u64,
        mcp_servers: Vec<McpServerStatus>,
    },
    SessionInit {
        session_id: String,
        model: String,
        tools: Vec<String>,
        mcp_servers: Vec<Value>,
    },
    StreamEvent {
        turn_id: Option<String>,
        event: Value,
    },
    /// One finished inference step: the unit the host records as one assistant
    /// message (`Completed(ToolUse)` for a tool batch).
    Completed {
        turn_id: Option<String>,
        message_id: String,
        stop_reason: Option<String>,
        content: Vec<Value>,
        usage: Value,
    },
    /// An MCP call the SDK is now blocked on until [`HostFrame::ToolResult`].
    ToolCall {
        turn_id: Option<String>,
        call_id: String,
        name: String,
        input: Value,
    },
    TurnResult {
        turn_id: Option<String>,
        subtype: String,
        is_error: bool,
        #[serde(default)]
        num_turns: Option<u64>,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default)]
        usage: Value,
        /// The HTTP status the CLI saw when the turn failed (429, 401, ...).
        #[serde(default)]
        api_error_status: Option<u16>,
        /// The CLI's own short message for a failed turn.
        #[serde(default)]
        error_text: Option<String>,
    },
    /// The plan window the CLI reports (5h/7d). Observation only: it carries no
    /// request outcome.
    RateLimit {
        #[serde(default)]
        status: Option<String>,
        /// Unix seconds at which the window resets.
        #[serde(default)]
        resets_at: Option<f64>,
        #[serde(default)]
        rate_limit_type: Option<String>,
        #[serde(default)]
        utilization: Option<f64>,
    },
    Rejected {
        turn_id: Option<String>,
        reason: String,
    },
    /// The bridge killed the Claude Code child and is exiting.
    Fatal {
        code: String,
        message: String,
        #[serde(default)]
        detail: Option<Value>,
    },
    Bye,
}

pub fn encode(frame: &HostFrame) -> Result<Vec<u8>, ProtocolError> {
    let body = serde_json::to_vec(frame).map_err(ProtocolError::Malformed)?;
    if body.is_empty() || body.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::BadLength(
            body.len().try_into().unwrap_or(u32::MAX),
        ));
    }
    let mut bytes = Vec::with_capacity(4 + body.len());
    bytes.extend_from_slice(&(body.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

/// Reads whole frames. The length is validated before any allocation.
pub struct FrameReader<R> {
    input: R,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub const fn new(input: R) -> Self {
        Self { input }
    }

    /// `Ok(None)` is a clean end between frames.
    ///
    /// # Errors
    /// An invalid length, truncation, a frame that is not a known frame, or an I/O error.
    pub async fn read(&mut self) -> Result<Option<BridgeFrame>, ProtocolError> {
        let mut head = [0u8; 4];
        let mut filled = 0;
        while filled < head.len() {
            let read = self.input.read(&mut head[filled..]).await?;
            if read == 0 {
                return if filled == 0 {
                    Ok(None)
                } else {
                    Err(ProtocolError::Truncated)
                };
            }
            filled += read;
        }
        let length = u32::from_be_bytes(head);
        if length == 0 || length as usize > MAX_FRAME_BYTES {
            return Err(ProtocolError::BadLength(length));
        }
        let mut body = vec![0u8; length as usize];
        self.input.read_exact(&mut body).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                ProtocolError::Truncated
            } else {
                ProtocolError::Io(error)
            }
        })?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(ProtocolError::Malformed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(json: &str) -> Vec<u8> {
        let mut bytes = (json.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(json.as_bytes());
        bytes
    }

    async fn read_all(bytes: Vec<u8>) -> Result<Vec<BridgeFrame>, ProtocolError> {
        let mut reader = FrameReader::new(std::io::Cursor::new(bytes));
        let mut frames = Vec::new();
        while let Some(frame) = reader.read().await? {
            frames.push(frame);
        }
        Ok(frames)
    }

    #[tokio::test]
    async fn bridge_frames_decode_in_sequence() {
        let mut bytes = raw(
            r#"{"type":"ready","ready_ms":5,"cli_pid":3,"mcp_timeout_ms":100000000,"mcp_servers":[{"name":"evorch","status":"connected","tools":["a"]}]}"#,
        );
        bytes.extend(raw(r#"{"type":"tool_call","turn_id":"t","call_id":"toolu_1","name":"mcp__evorch__a","input":{"x":1}}"#));
        bytes.extend(raw(r#"{"type":"bye"}"#));
        let frames = read_all(bytes).await.unwrap();
        assert!(matches!(&frames[0], BridgeFrame::Ready { ready_ms: 5, .. }));
        assert!(
            matches!(&frames[1], BridgeFrame::ToolCall { call_id, .. } if call_id == "toolu_1")
        );
        assert_eq!(frames[2], BridgeFrame::Bye);
    }

    #[tokio::test]
    async fn text_on_the_pipe_is_a_length_error_not_a_frame() {
        let error = read_all(b"Warning: noisy stdout\n".to_vec())
            .await
            .unwrap_err();
        assert!(matches!(error, ProtocolError::BadLength(_)), "{error}");
        assert!(matches!(
            read_all(vec![0, 0, 0, 0]).await.unwrap_err(),
            ProtocolError::BadLength(0)
        ));
        let oversized = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes().to_vec();
        assert!(matches!(
            read_all(oversized).await.unwrap_err(),
            ProtocolError::BadLength(_)
        ));
    }

    #[tokio::test]
    async fn truncation_and_unknown_frames_are_errors() {
        let mut truncated = raw(r#"{"type":"bye"}"#);
        truncated.pop();
        assert!(matches!(
            read_all(truncated).await.unwrap_err(),
            ProtocolError::Truncated
        ));
        assert!(matches!(
            read_all(vec![0, 0]).await.unwrap_err(),
            ProtocolError::Truncated
        ));
        assert!(matches!(
            read_all(raw(r#"{"type":"something_new"}"#))
                .await
                .unwrap_err(),
            ProtocolError::Malformed(_)
        ));
        assert!(matches!(
            read_all(raw("[1]")).await.unwrap_err(),
            ProtocolError::Malformed(_)
        ));
    }

    #[test]
    fn host_frames_encode_with_the_node_side_shape() {
        let bytes = encode(&HostFrame::ToolResult {
            call_id: "toolu_1".into(),
            content: vec![ToolContent::Text { text: "no".into() }],
            is_error: true,
        })
        .unwrap();
        let length = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert_eq!(length, bytes.len() - 4);
        let value: Value = serde_json::from_slice(&bytes[4..]).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"type":"tool_result","call_id":"toolu_1","content":[{"type":"text","text":"no"}],"is_error":true})
        );
        let shutdown: Value =
            serde_json::from_slice(&encode(&HostFrame::Shutdown).unwrap()[4..]).unwrap();
        assert_eq!(shutdown, serde_json::json!({"type":"shutdown"}));
    }
}
