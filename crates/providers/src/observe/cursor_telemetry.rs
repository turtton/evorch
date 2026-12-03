//! Cursor attempt の通信計測を集計する。
//!
//! 送受信の各所が短い同期区間で数値だけを更新し、attempt の終端で一度だけ
//! [`CursorTransportObservation`] へ写す。ネットワーク I/O 中にロックを持たず、
//! 本文・認証情報・URL・アドレスは受け取らない。

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use event_bus::{
    CursorHttpVersion, CursorRunSseReason, CursorTransportObservation, CursorTransportPath,
};
use tokio::time::Instant;

#[derive(Default)]
struct State {
    first_body_at: Option<Instant>,
    first_reasoning_at: Option<Instant>,
    append_count: u64,
    append_rtt_total: Duration,
    append_rtt_max: Option<Duration>,
    receive_blocked: Duration,
    queue_wait_started_at: Option<Instant>,
    http_version: Option<CursorHttpVersion>,
    connection_reused: Option<bool>,
    context_tokens: Option<u64>,
    transport_path: Option<CursorTransportPath>,
    run_sse_reason: Option<CursorRunSseReason>,
}

/// attempt ごとの集計器。clone は同じ集計を共有する。
#[derive(Clone, Default)]
pub(crate) struct CursorTelemetry(Arc<Mutex<State>>);

impl CursorTelemetry {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Run 応答 body の最初の空でない chunk をアプリが取得した。
    pub(crate) fn note_body_chunk(&self, len: usize) {
        if len > 0 {
            self.state().first_body_at.get_or_insert_with(Instant::now);
        }
    }

    /// 最初の空でない reasoning を解釈した。
    pub(crate) fn note_reasoning(&self) {
        self.state()
            .first_reasoning_at
            .get_or_insert_with(Instant::now);
    }

    /// checkpoint の占有量。最後の有効な値を残す。
    pub(crate) fn note_context_tokens(&self, tokens: u64) {
        self.state().context_tokens = Some(tokens);
    }

    /// 同じ attempt のまま、受信接続の計測だけを新しい経路へ切り替える。
    pub(crate) fn select_transport(&self, reason: Option<CursorRunSseReason>) {
        let mut state = self.state();
        state.transport_path = Some(if reason.is_some() {
            CursorTransportPath::RunSse
        } else {
            CursorTransportPath::H2Run
        });
        state.run_sse_reason = reason;
        state.http_version = None;
        state.connection_reused = None;
    }

    /// Run 応答から識別できた HTTP 版と接続再利用。
    pub(crate) fn note_run_response(
        &self,
        version: Option<CursorHttpVersion>,
        connection_reused: Option<bool>,
    ) {
        let mut state = self.state();
        state.http_version = version;
        state.connection_reused = connection_reused;
    }

    /// reader の停止として数えるのは、必須返信のために FIFO の空きを待つ間だけ。
    pub(crate) fn begin_queue_wait(&self) -> QueueWait<'_> {
        let mut state = self.state();
        debug_assert!(state.queue_wait_started_at.is_none());
        state.queue_wait_started_at = Some(Instant::now());
        QueueWait(self)
    }

    /// BidiAppend の送信を開始する。
    pub(crate) fn begin_append(&self) -> AppendTimer<'_> {
        self.state().append_count += 1;
        AppendTimer {
            telemetry: self,
            started_at: Instant::now(),
        }
    }

    /// 終端で一度だけ呼ぶ。`started_at` は `RequestStarted` と同じ起点。
    pub(crate) fn snapshot(&self, started_at: Instant) -> CursorTransportObservation {
        let state = self.state();
        let since_start =
            |at: Option<Instant>| at.map(|at| millis(at.saturating_duration_since(started_at)));
        // Cancellation can snapshot while the interrupted wait still owns its guard.
        let receive_blocked = state.receive_blocked
            + state
                .queue_wait_started_at
                .map_or(Duration::ZERO, |at| at.elapsed());
        CursorTransportObservation {
            first_body_byte_ms: since_start(state.first_body_at),
            first_reasoning_ms: since_start(state.first_reasoning_at),
            append_count: state.append_count,
            append_rtt_total_ms: millis(state.append_rtt_total),
            append_rtt_max_ms: state.append_rtt_max.map(millis),
            receive_blocked_on_append_ms: millis(receive_blocked),
            http_version: state.http_version,
            connection_reused: state.connection_reused,
            context_tokens: state.context_tokens,
            transport_path: state.transport_path.unwrap_or(CursorTransportPath::RunSse),
            run_sse_reason: state.run_sse_reason,
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// 送信開始から応答ヘッダーまたは送信エラー確定までを測る。
///
/// 完了前に drop (cancel) されたものは件数だけが残る。
pub(crate) struct AppendTimer<'a> {
    telemetry: &'a CursorTelemetry,
    started_at: Instant,
}

impl AppendTimer<'_> {
    /// 応答ヘッダーまたは送信エラーが確定した。
    pub(crate) fn finish(self) {
        let elapsed = self.started_at.elapsed();
        let mut state = self.telemetry.state();
        state.append_rtt_total += elapsed;
        state.append_rtt_max = Some(state.append_rtt_max.map_or(elapsed, |max| max.max(elapsed)));
    }
}

pub(crate) struct QueueWait<'a>(&'a CursorTelemetry);

impl Drop for QueueWait<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        if let Some(started_at) = state.queue_wait_started_at.take() {
            state.receive_blocked += started_at.elapsed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: 仮想時計と 3 回の append (正常 2 回、cancel 1 回)
    // When: 時間を進めて snapshot
    // Then: 合計・最大・件数が算術どおりで、送信の時間は停止時間に含めない
    #[tokio::test(start_paused = true)]
    async fn append_timing_arithmetic_and_cancel() {
        let telemetry = CursorTelemetry::default();
        let started_at = Instant::now();

        let first = telemetry.begin_append();
        tokio::time::advance(Duration::from_millis(40)).await;
        first.finish();

        let second = telemetry.begin_append();
        tokio::time::advance(Duration::from_millis(25)).await;
        second.finish();

        let _cancelled = telemetry.begin_append();
        tokio::time::advance(Duration::from_millis(7)).await;

        let snapshot = telemetry.snapshot(started_at);
        assert_eq!(snapshot.append_count, 3);
        assert_eq!(snapshot.append_rtt_total_ms, 65);
        assert_eq!(snapshot.append_rtt_max_ms, Some(40));
        assert_eq!(snapshot.receive_blocked_on_append_ms, 0);
    }

    // Given: 完了した満杯待ちと、終端で打ち切られる満杯待ち
    // When: 待ちの guard が生きている間に snapshot
    // Then: どちらも停止時間に数え、後から待ちが解けても終端の観測値は変わらない
    #[tokio::test(start_paused = true)]
    async fn queue_wait_includes_the_active_interval_at_snapshot() {
        let started_at = Instant::now();
        let telemetry = CursorTelemetry::default();
        let wait = telemetry.begin_queue_wait();
        tokio::time::advance(Duration::from_millis(30)).await;
        drop(wait);
        tokio::time::advance(Duration::from_millis(90)).await;
        let cancelled = telemetry.begin_queue_wait();
        tokio::time::advance(Duration::from_millis(7)).await;
        let snapshot = telemetry.snapshot(started_at);
        drop(cancelled);
        assert_eq!(snapshot.receive_blocked_on_append_ms, 37);
    }

    // Given: append を一度も完了していない attempt / When: snapshot / Then: 最大は None で 0 と区別できる
    #[tokio::test(start_paused = true)]
    async fn no_completed_append_has_no_max_and_cancel_counts_only() {
        let telemetry = CursorTelemetry::default();
        let started_at = Instant::now();
        let _cancelled = telemetry.begin_append();

        let snapshot = telemetry.snapshot(started_at);
        assert_eq!(snapshot.append_count, 1);
        assert_eq!(snapshot.append_rtt_total_ms, 0);
        assert_eq!(snapshot.append_rtt_max_ms, None);
        assert_eq!(snapshot.receive_blocked_on_append_ms, 0);
    }

    // Given: body の最初の chunk と reasoning が起点から異なる時刻に届く
    // When: 空 chunk と 2 回目以降を含めて記録して snapshot
    // Then: 最初の空でない chunk と最初の reasoning の時刻だけが起点からの ms になる
    #[tokio::test(start_paused = true)]
    async fn first_body_and_reasoning_are_first_non_empty_observations() {
        let telemetry = CursorTelemetry::default();
        let started_at = Instant::now();

        tokio::time::advance(Duration::from_millis(10)).await;
        telemetry.note_body_chunk(0);
        assert_eq!(telemetry.snapshot(started_at).first_body_byte_ms, None);

        tokio::time::advance(Duration::from_millis(5)).await;
        telemetry.note_body_chunk(3);
        tokio::time::advance(Duration::from_millis(100)).await;
        telemetry.note_body_chunk(9);
        telemetry.note_reasoning();
        tokio::time::advance(Duration::from_millis(1)).await;
        telemetry.note_reasoning();

        let snapshot = telemetry.snapshot(started_at);
        assert_eq!(snapshot.first_body_byte_ms, Some(15));
        assert_eq!(snapshot.first_reasoning_ms, Some(115));
    }

    // Given: checkpoint の占有量が複数回届く / When: 記録 / Then: 最後の値を残し、未報告は None
    #[tokio::test(start_paused = true)]
    async fn context_tokens_keeps_the_last_reported_value() {
        let telemetry = CursorTelemetry::default();
        let started_at = Instant::now();
        assert_eq!(telemetry.snapshot(started_at).context_tokens, None);
        telemetry.note_context_tokens(10);
        telemetry.note_context_tokens(31);
        assert_eq!(telemetry.snapshot(started_at).context_tokens, Some(31));
    }

    // Given: 起点より前の時刻 / When: snapshot / Then: 負にならず 0 に丸める
    #[tokio::test(start_paused = true)]
    async fn observation_before_the_origin_saturates_to_zero() {
        let telemetry = CursorTelemetry::default();
        telemetry.note_reasoning();
        tokio::time::advance(Duration::from_millis(5)).await;
        let started_at = Instant::now();
        assert_eq!(telemetry.snapshot(started_at).first_reasoning_ms, Some(0));
    }
}
