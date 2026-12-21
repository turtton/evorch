//! SSE バイトストリームを canonical 差分イベント列へ変換するアダプタ。
//!
//! reqwest のレスポンス本文バイト列を [`SseParser`] へ投入し、確定した
//! フレームを wire 層のインタプリタ ([`WireStreamInterpreter`]) へ渡し、
//! 解釈結果を [`StreamEvent`] 列として流す。完了シグナルを受け取った
//! 時点で [`StreamAccumulator`] を確定させ、usage を発行し、
//! [`StreamEvent::Completed`] を最後のイベントとして流す。

use std::collections::VecDeque;
use std::pin::Pin;

use bytes::Bytes;
use futures_core::Stream;
use futures_util::StreamExt;

use super::UsageEmitter;
use super::map_request_error;
use crate::error::ProviderError;
use crate::message::{FinishReason, Message, Usage};
use crate::observe::AttemptObserver;
use crate::sse::{SseFrame, SseParseError, SseParser};
use crate::stream::{DeltaStream, StreamAccumulator, StreamEvent};

/// Transport errors are classified before the shared SSE interpreter sees them.
type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send>>;

/// 1 フレーム (または終端) の wire 解釈結果。
#[derive(Debug, Default)]
pub(crate) struct FrameInterpretation {
    /// ストリームへ投下する canonical イベント列。
    pub events: Vec<StreamEvent>,
    /// ストリーム完了シグナル。完了を意味するフレーム (`[DONE]` /
    /// `message_stop` 等) を解釈した時点で、それまでに蓄積した usage と
    /// 終了理由を伴って `Some` になる。完了フレーム以前に受け取った
    /// usage はインタプリタが内部状態として保持する。
    pub completion: Option<(Usage, FinishReason)>,
    /// この解釈結果の canonical イベントを、生成速度の観測には数えない。
    /// 終端での引数補完や JSON の閉じ処理、空入力から組み立てた断片など、
    /// 受け取った生成差分ではないイベントを新観測だけから除くために使う。
    pub generation_excluded: bool,
}

/// wire 形式の SSE フレームを canonical イベント列へ解釈するインタプリタ。
///
/// 各プロバイダの wire モジュールがこのトレイトを実装し
/// [`adapt_sse_stream`] へ渡す。完了シグナルは状態照会メソッドではなく
/// 解釈結果 ([`FrameInterpretation::completion`]) の一部として返す。
/// これにより「どのフレームが完了を引き起こしたか」という対応が 1 つの
/// 戻り値に閉じ、実装側は完了判定の状態照会タイミングを気にせず済む。
///
/// 既に本トレイトを実装した型を包む転送用ラッパーは作らず、その型を直接
/// [`adapt_sse_stream`] へ渡す。ラッパーは既定実装を持つメソッド
/// ([`Self::take_message`] / [`Self::finalize_message`]) の委譲漏れを
/// コンパイルエラーにできず、終端ポリシーを黙って失う。
pub(crate) trait WireStreamInterpreter: Send {
    /// 1 フレームを解釈する。
    ///
    /// # Errors
    /// フレームの内容が wire 形式として不正な場合 [`ProviderError`] を返す。
    fn interpret(&mut self, frame: SseFrame) -> Result<FrameInterpretation, ProviderError>;

    /// 入力終端処理。パーサーの残りフレーム処理が終わった後に 1 回だけ
    /// 呼ばれ、インタプリタ内部に残った状態を解釈する。完了シグナルを
    /// 終端で出す実装 (入力終了をもって完了とみなす等) はここで
    /// `completion: Some` を返す。
    ///
    /// # Errors
    /// 終端状態が wire 形式として不正な場合 [`ProviderError`] を返す。
    fn finish(&mut self) -> Result<FrameInterpretation, ProviderError>;

    /// Provider-native message assembly may retain data absent from display deltas.
    fn take_message(&mut self) -> Option<Message> {
        None
    }

    /// Apply wire-specific terminal policy after canonical/native message assembly.
    /// This must not infer a shared tool-execution policy from the finish reason.
    fn finalize_message(&mut self, _message: &mut Message) {}

    /// 直近に返した完了の usage が wire 上で報告されていたか。
    ///
    /// 完了を返した後にポンプが 1 回照会する。`false` のとき完了に載せた
    /// [`Usage`] は実測値ではなく代替値であり、ポンプは usage 発行と cache
    /// 観測を行わず、診断で未報告を記録する。usage を必ず報告する wire は
    /// 既定の `true` のままでよい。
    fn usage_reported(&self) -> bool {
        true
    }
}

/// SSE バイト列を canonical イベント列へ変換するポンプ。
///
/// バイトチャンクを [`SseParser`] へ投入し、確定フレームをインタプリタへ
/// 渡して解釈結果をキューイングする。完了シグナル受理時には
/// アキュムレータを確定させて usage を発行し、[`StreamEvent::Completed`]
/// をキューイングして以降の入力を無視する。
///
/// usage 発行の所有権はこのポンプの完了シグナル受理にのみ属し、受理時に
/// ちょうど 1 回発行してポンプは終了する。完了後に届いたフレームは解釈せず
/// 破棄する。完了シグナル不落の EOF・トランスポートエラー・インタプリタ
/// エラー・`Completed` 受領前のコンシューマドロップでは usage を 1 件も
/// 発行しない。これらの経路で発行される観測イベント
/// [`event_bus::ProviderEvent::RequestFailed`] は観測面の出来事であり、
/// usage ではない。
pub(crate) struct SsePump<I> {
    parser: SseParser,
    interpreter: I,
    accumulator: StreamAccumulator,
    usage: UsageEmitter,
    model: String,
    observer: AttemptObserver,
    pending: VecDeque<Result<StreamEvent, ProviderError>>,
    done: bool,
}

impl<I: WireStreamInterpreter> SsePump<I> {
    fn new(interpreter: I, usage: UsageEmitter, model: String, observer: AttemptObserver) -> Self {
        Self {
            parser: SseParser::new(),
            interpreter,
            accumulator: StreamAccumulator::default(),
            usage,
            model,
            observer,
            pending: VecDeque::new(),
            done: false,
        }
    }

    /// キュー済みイベントを 1 つ取り出す。
    fn pop_pending(&mut self) -> Option<Result<StreamEvent, ProviderError>> {
        self.pending.pop_front()
    }

    /// 完了または致命的エラーにより入力の消化を止めたかどうか。
    fn is_done(&self) -> bool {
        self.done
    }

    /// バイトチャンクを消化する。
    fn push_chunk(&mut self, chunk: &[u8]) {
        // A chunk of bytes is one receive unit: deltas interpreted from it are not
        // separate observations in time from each other.
        self.observer.begin_generation_batch();
        match self.parser.feed(chunk) {
            Ok(frames) => self.absorb(frames),
            Err(err) => self.fail_with_sse_error(err),
        }
    }

    /// 入力終端を消化する。パーサーの残りを処理してから
    /// インタプリタの終端処理を行い、以降の入力読み込みを止める。
    fn finish_tail(&mut self) {
        let tail = self
            .parser
            .finish()
            .map_err(|err| ProviderError::InvalidSse { detail: err.detail })
            .and_then(|frames| {
                frames.into_iter().try_for_each(|frame| {
                    if !self.done {
                        let interpretation = self.interpreter.interpret(frame)?;
                        self.absorb_interpretation(interpretation);
                    }
                    Ok(())
                })
            });
        match tail {
            Ok(()) => {}
            Err(ProviderError::InvalidJson { .. } | ProviderError::InvalidSse { .. }) => {
                // issue #108: 未終端 tail の解析失敗は切断として扱い、エラー項目や
                // finish による完了を流さず、上位の中途 EOF リトライへ委ねる。
                tracing::debug!("truncated SSE tail discarded at EOF");
                self.observer.emit_failed(&ProviderError::Request(
                    "stream ended without completion signal".to_string(),
                ));
                self.done = true;
                return;
            }
            Err(error) => {
                self.push_transport_error(error);
                return;
            }
        }
        if !self.done {
            match self.interpreter.finish() {
                Ok(interpretation) => self.absorb_interpretation(interpretation),
                Err(err) => {
                    self.observer.emit_failed(&err);
                    self.pending.push_back(Err(err));
                }
            }
        }
        // 完了シグナル無しの入力終了は、canonical イベント列には Err を流さず
        // 従来どおり静かに終える (DeltaStream の契約は変更しない) が、attempt
        // 観測上は中途 EOF として Transport 失敗を 1 件発行する。
        if !self.done {
            let error =
                ProviderError::Request("stream ended without completion signal".to_string());
            self.observer.emit_failed(&error);
        }
        self.done = true;
    }

    /// トランスポート層エラーをキューイングし、入力の消化を止める。
    fn push_transport_error(&mut self, err: ProviderError) {
        self.observer.emit_failed(&err);
        self.pending.push_back(Err(err));
        self.done = true;
    }

    /// 確定フレーム列を順にインタプリタへ渡す。
    ///
    /// 完了シグナルが現れた時点で残りのフレームは破棄する
    /// (完了後のフレームに意味はないため)。
    fn absorb(&mut self, frames: Vec<SseFrame>) {
        for frame in frames {
            match self.interpreter.interpret(frame) {
                Ok(interpretation) => {
                    self.absorb_interpretation(interpretation);
                    if self.done {
                        return;
                    }
                }
                Err(err) => {
                    self.observer.emit_failed(&err);
                    self.pending.push_back(Err(err));
                    self.done = true;
                    return;
                }
            }
        }
    }

    /// 解釈結果をキューイングし、完了シグナルがあれば最終応答を組み立てる。
    ///
    /// 完了時はアキュムレータを確定させて usage を 1 回だけ発行し、
    /// [`StreamEvent::Completed`] を最後にキューイングする。
    fn absorb_interpretation(&mut self, interpretation: FrameInterpretation) {
        let counted = !interpretation.generation_excluded;
        for event in interpretation.events {
            self.observer.note_delta(&event);
            if counted {
                self.observer.note_generation(&event);
            }
            self.accumulator.feed(&event);
            self.pending.push_back(Ok(event));
        }
        if let Some((usage, finish_reason)) = interpretation.completion {
            let accumulator = std::mem::take(&mut self.accumulator);
            for call in accumulator.malformed_tool_calls() {
                self.observer.emit_malformed_tool_call(&call);
            }
            let mut response = accumulator.finish(usage, finish_reason);
            if let Some(message) = self.interpreter.take_message() {
                response.message = message;
            }
            self.interpreter.finalize_message(&mut response.message);
            response.usage_reported = self.interpreter.usage_reported();
            if response.usage_reported {
                self.usage.emit_usage(&self.model, &response.usage);
            } else {
                // 未報告をゼロ使用量として発行・観測すると、予算や cache 比率を黙って歪める。
                self.observer.mark_usage_missing();
            }
            self.observer
                .emit_completed(&response.usage, response.finish_reason.clone());
            self.pending
                .push_back(Ok(StreamEvent::Completed { response }));
            self.done = true;
        }
    }

    /// SSE 解析エラーを [`ProviderError::InvalidSse`] としてキューイングし、
    /// 入力の消化を止める。
    fn fail_with_sse_error(&mut self, err: SseParseError) {
        let error = ProviderError::InvalidSse { detail: err.detail };
        self.observer.emit_failed(&error);
        self.pending.push_back(Err(error));
        self.done = true;
    }
}

/// reqwest のレスポンス本文バイトストリームを [`DeltaStream`] へ変換する。
///
/// バイトチャンクは任意の境界で [`SseParser`] へ投入され、確定フレームが
/// `interpreter` へ渡される。`interpreter` が完了シグナルを返した時点で
/// アキュムレータを確定させ、`usage` をちょうど 1 回発行して
/// [`StreamEvent::Completed`] を流す。バス未設定の [`UsageEmitter`]
/// を渡せば発行は no-op になる。完了シグナルが来ないまま入力が終了した
/// 場合は `Completed` を流さずにストリームを終える。この中途 EOF は
/// canonical 契約上は静かな終了だが、attempt 観測上は Transport の
/// [`event_bus::ProviderEvent::RequestFailed`] として発行される。
///
/// usage 発行の所有権は完了シグナルの受理にのみ属し、受理時にちょうど
/// 1 回発行してポンプは終了する。完了後に届いたフレームは解釈せず破棄する。
/// 完了シグナル不落の EOF・トランスポートエラー・インタプリタエラー・
/// `Completed` 受領前のコンシューマドロップでは usage を 1 件も発行しない
/// (これらの経路の [`event_bus::ProviderEvent::RequestFailed`] は観測面の
/// 出来事であり usage ではない)。
#[allow(dead_code)] // TODO(T5/T6): provider 実装が利用するまでの一時許可
pub(crate) fn adapt_sse_stream<I>(
    byte_stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    interpreter: I,
    usage: UsageEmitter,
    model: String,
    observer: AttemptObserver,
) -> DeltaStream
where
    I: WireStreamInterpreter + 'static,
{
    adapt_sse_stream_with_errors(
        byte_stream.map(|chunk| chunk.map_err(map_request_error)),
        interpreter,
        usage,
        model,
        observer,
    )
}

/// Accept another HTTP transport without duplicating SSE completion/usage ownership.
pub(crate) fn adapt_sse_stream_with_errors<I>(
    byte_stream: impl Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
    interpreter: I,
    usage: UsageEmitter,
    model: String,
    observer: AttemptObserver,
) -> DeltaStream
where
    I: WireStreamInterpreter + 'static,
{
    let byte_stream: ByteStream = Box::pin(byte_stream);
    Box::pin(futures_util::stream::unfold(
        (
            SsePump::new(interpreter, usage, model, observer),
            byte_stream,
        ),
        |(mut pump, mut byte_stream)| async move {
            loop {
                if let Some(event) = pump.pop_pending() {
                    return Some((event, (pump, byte_stream)));
                }
                if pump.is_done() {
                    return None;
                }
                match byte_stream.next().await {
                    Some(Ok(chunk)) => pump.push_chunk(&chunk),
                    Some(Err(err)) => pump.push_transport_error(err),
                    None => pump.finish_tail(),
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests;
