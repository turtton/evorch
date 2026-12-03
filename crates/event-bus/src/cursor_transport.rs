//! Cursor の attempt ごとの通信計測。
//!
//! [`ProviderEvent::RequestCompleted`](crate::ProviderEvent::RequestCompleted) と
//! [`ProviderEvent::RequestFailed`](crate::ProviderEvent::RequestFailed) の終端に、Cursor の
//! 開始済み attempt に限って載る。数値・真偽・閉じた enum だけの allowlist 型で、本文、
//! reasoning、tool 引数、認証情報、URL、エラー文字列、接続先アドレスを持たない。
//! 得られなかった値は `None` とし、推定や前回値で埋めない。

use serde::{Deserialize, Serialize};

/// Run の受信接続で実測した HTTP 版。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorHttpVersion {
    /// HTTP/0.9。
    #[serde(rename = "http/0.9")]
    Http09,
    /// HTTP/1.0。
    #[serde(rename = "http/1.0")]
    Http10,
    /// HTTP/1.1。
    #[serde(rename = "http/1.1")]
    Http11,
    /// HTTP/2。
    #[serde(rename = "h2")]
    Http2,
    /// HTTP/3。
    #[serde(rename = "h3")]
    Http3,
}

/// Cursor の Run を運んだ経路。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorTransportPath {
    /// HTTP/1 の RunSSE と unary BidiAppend。
    RunSse,
    /// 直結 TLS 上の HTTP/2 双方向 Run。
    H2Run,
}

/// RunSSE を選んだ理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorRunSseReason {
    /// 平文の endpoint。
    PlainHttp,
    /// プロキシ経由、または直結と確認できない endpoint。
    Proxy,
    /// H2 の開始交渉で RunSSE へ切り替えた。
    Unsupported,
    /// 以前の H2 失敗による一時固定。
    Cooldown,
    /// 同じ endpoint の初回交渉が進行中、または試行枠が埋まっている。
    Negotiating,
}

/// Cursor の 1 attempt の通信計測。起点は `RequestStarted` と同じ単調時計。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorTransportObservation {
    /// 起点から、Run 応答 body の最初の空でない chunk をアプリが取得するまで (ミリ秒)。
    /// ヘッダー、append の応答、完全な frame の成立は数えない。
    pub first_body_byte_ms: Option<u64>,
    /// 起点から、最初の空でない reasoning を解釈するまで (ミリ秒)。TTFT とは独立。
    pub first_reasoning_ms: Option<u64>,
    /// 送信を開始した BidiAppend の数 (初回・heartbeat を含む)。
    pub append_count: u64,
    /// 完了した BidiAppend のクライアント側往復時間の合計 (ミリ秒)。
    pub append_rtt_total_ms: u64,
    /// 完了した BidiAppend の往復時間の最大 (ミリ秒)。完了したものがなければ `None`。
    pub append_rtt_max_ms: Option<u64>,
    /// 受信が送信 FIFO の空き待ちで進めなかった時間の合計 (ミリ秒)。ACK・drain は含めない。
    pub receive_blocked_on_append_ms: u64,
    /// Run 応答の HTTP 版。応答前の失敗・識別不能なら `None`。
    pub http_version: Option<CursorHttpVersion>,
    /// Run の受信接続が既に使われた TCP/TLS 接続だったか。識別不能なら `None`。
    pub connection_reused: Option<bool>,
    /// この attempt で最後に得た checkpoint の占有量。未報告なら `None`。
    pub context_tokens: Option<u64>,
    /// Run を運んだ経路。
    pub transport_path: CursorTransportPath,
    /// RunSSE を選んだ理由（H2 または未選択なら省略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_sse_reason: Option<CursorRunSseReason>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderEvent, ProviderFailureKind};

    fn failed(cursor_transport: Option<CursorTransportObservation>) -> ProviderEvent {
        ProviderEvent::RequestFailed {
            request_id: "req-1".into(),
            provider: "cursor".into(),
            profile: None,
            protocol: "cursor-agent".into(),
            model: "model-1".into(),
            streaming: true,
            duration_ms: 5,
            failure: ProviderFailureKind::Transport,
            run_id: None,
            purpose: None,
            detail: None,
            cursor_transport,
        }
    }

    // Given: an event without an observation and one written before the field existed
    // When: serialized and read back
    // Then: the key is absent, and the old payload reads as `None`
    #[test]
    fn absent_observation_is_omitted_and_old_payloads_read_as_none() {
        let json = serde_json::to_value(failed(None)).unwrap();
        assert!(
            !json["payload"]
                .as_object()
                .unwrap()
                .contains_key("cursor_transport")
        );

        let restored: ProviderEvent = serde_json::from_value(json).unwrap();

        assert_eq!(restored, failed(None));
    }

    // Given: an observation with known and unknown fields / When: round-tripped through JSON
    // Then: it is restored unchanged and spells its closed labels as documented
    #[test]
    fn observation_round_trips_with_closed_labels() {
        let observation = CursorTransportObservation {
            first_body_byte_ms: Some(12),
            first_reasoning_ms: None,
            append_count: 3,
            append_rtt_total_ms: 40,
            append_rtt_max_ms: Some(25),
            receive_blocked_on_append_ms: 7,
            http_version: Some(CursorHttpVersion::Http11),
            connection_reused: Some(true),
            context_tokens: Some(31),
            transport_path: CursorTransportPath::RunSse,
            run_sse_reason: Some(CursorRunSseReason::Cooldown),
        };
        let json = serde_json::to_value(failed(Some(observation.clone()))).unwrap();
        let payload = &json["payload"]["cursor_transport"];

        assert_eq!(payload["http_version"], "http/1.1");
        assert_eq!(payload["transport_path"], "run_sse");
        assert_eq!(payload["run_sse_reason"], "cooldown");
        let restored: ProviderEvent = serde_json::from_value(json).unwrap();
        assert_eq!(restored, failed(Some(observation)));
    }
}
