//! 公式 compaction 専用 SSE パス。通常生成の StreamEvent には暗号文を流さない。

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::Deserialize;

use super::{CodexClient, PROVIDER_LABEL, ResponseMode};
use crate::http::{UsageEmitter, map_request_error};
use crate::sse::{SseFrame, SseParser};

use crate::{ChatRequest, CompactionResult, Compactor, FinishReason, ProviderError, Usage};

#[async_trait]
impl Compactor for CodexClient {
    async fn compact(&self, request: &ChatRequest) -> Result<CompactionResult, ProviderError> {
        crate::message::video::check_unsupported(request)?;
        let token = self.authorize(request, true).await?;
        let scope = self.responses_scope(request, &token);
        let wire = self
            .scoped_wire_request(request, &scope)
            .await?
            .with_compaction_trigger();
        let mut observer = self.observer(request, true);
        let result = async {
            let response = self
                .send_response(
                    request,
                    &wire,
                    &token,
                    ResponseMode::Compaction,
                    &mut observer,
                )
                .await?;
            let mut stream = response.bytes_stream();
            let mut parser = SseParser::new();
            let mut compaction = CompactionStream::default();
            let origin = crate::CompactionOrigin::from_scope(&scope);
            while let Some(chunk) = stream.next().await {
                let frames = parser
                    .feed(&chunk.map_err(map_request_error)?)
                    .map_err(|_| invalid("Codex compaction SSE の解析に失敗しました"))?;
                for frame in frames {
                    if let Some(mut result) = compaction.interpret(frame)? {
                        result.origin = Some(origin);
                        return Ok(result);
                    }
                }
            }
            for frame in parser
                .finish()
                .map_err(|_| invalid("Codex compaction SSE 終端が不正です"))?
            {
                if let Some(mut result) = compaction.interpret(frame)? {
                    result.origin = Some(origin);
                    return Ok(result);
                }
            }
            Err(invalid(
                "Codex compaction response ended without completion",
            ))
        }
        .await;
        match &result {
            Ok(result) => {
                if result.usage_reported {
                    UsageEmitter::new(self.event_bus.clone(), PROVIDER_LABEL)
                        .emit_usage(&request.model, &result.usage);
                } else {
                    observer.mark_usage_missing();
                }
                observer.emit_completed(&result.usage, FinishReason::Stop);
            }
            Err(error) => observer.emit_failed(error),
        }
        result
    }
}

#[derive(Default)]
struct CompactionStream {
    encrypted_content: Option<String>,
}

impl CompactionStream {
    fn interpret(&mut self, frame: SseFrame) -> Result<Option<CompactionResult>, ProviderError> {
        if frame.data.trim() == "[DONE]" {
            return Err(invalid(
                "Codex compaction response ended without completion",
            ));
        }
        // サーバーの本文や暗号文を診断・UI へ漏らさない。
        let value: serde_json::Value = serde_json::from_str(&frame.data)
            .map_err(|_| invalid("Codex compaction event の JSON が不正です"))?;
        let event = frame
            .event
            .as_deref()
            .or_else(|| value["type"].as_str())
            .ok_or_else(|| invalid("Codex compaction event 名がありません"))?;
        match event {
            "response.output_item.done" if value["item"]["type"] == "compaction" => {
                let blob = value["item"]["encrypted_content"]
                    .as_str()
                    .filter(|blob| !blob.is_empty())
                    .ok_or_else(|| invalid("Codex compaction item に暗号化状態がありません"))?;
                if self.encrypted_content.is_some() {
                    return Err(invalid("Codex compaction item が重複しています"));
                }
                self.encrypted_content = Some(blob.to_owned());
            }
            "response.completed" => {
                // Codex は compaction の usage を任意とする。null / キー欠落は未報告。
                let usage = match &value["response"]["usage"] {
                    serde_json::Value::Null => None,
                    usage => Some(
                        serde_json::from_value::<ResponseUsage>(usage.clone())
                            .map_err(|_| invalid("Codex compaction usage が不正です"))?,
                    ),
                };
                if usage.is_none() {
                    tracing::warn!(
                        response_id = value["response"]["id"].as_str(),
                        "Codex compaction response に usage がありません。使用量は未報告として扱います"
                    );
                }
                let usage_reported = usage.is_some();
                return Ok(Some(CompactionResult {
                    origin: None,
                    encrypted_content: self
                        .encrypted_content
                        .take()
                        .ok_or_else(|| invalid("Codex response に compaction item がありません"))?,
                    usage: usage.map_or_else(Usage::default, |usage| Usage {
                        context_tokens: None,
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        cache_read_tokens: usage.input_tokens_details.cached_tokens,
                        cache_write_tokens: 0,
                        reasoning_tokens: usage.output_tokens_details.reasoning_tokens,
                    }),
                    usage_reported,
                }));
            }
            "response.failed" | "response.incomplete" | "error" => {
                // The code is kept only when it is exactly the refusal of the access program, so
                // the caller can stop that member; any other failure stays as opaque as before.
                let code = match event {
                    "response.failed" => value["response"]["error"]["code"].as_str(),
                    "error" => value["error"]["code"]
                        .as_str()
                        .or_else(|| value["code"].as_str()),
                    _ => None,
                };
                if let Some(plan_code) = code.and_then(crate::SubscriptionCode::from_wire) {
                    return Err(ProviderError::Subscription(Box::new(
                        crate::SubscriptionFailure::new(
                            crate::SubscriptionSource::Stream,
                            plan_code,
                            None,
                            None,
                            None,
                        ),
                    )));
                }
                if code == Some(crate::error::ACCESS_PROGRAM_NOT_ENABLED) {
                    return Err(ProviderError::Http {
                        status: 400,
                        body: format!(
                            "{}: the requested access program is not enabled",
                            crate::error::ACCESS_PROGRAM_NOT_ENABLED
                        ),
                    });
                }
                return Err(invalid("Codex compaction が完了せず失敗しました"));
            }
            // message / reasoning / function_call などは通常生成として扱わない。
            _ => {}
        }
        Ok(None)
    }
}

fn invalid(detail: &str) -> ProviderError {
    ProviderError::InvalidSse {
        detail: detail.to_owned(),
    }
}

#[derive(Deserialize)]
struct ResponseUsage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(default)]
    input_tokens_details: InputTokenDetails,
    #[serde(default)]
    output_tokens_details: OutputTokenDetails,
}

#[derive(Deserialize, Default)]
struct InputTokenDetails {
    #[serde(default)]
    cached_tokens: u64,
}

#[derive(Deserialize, Default)]
struct OutputTokenDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[cfg(test)]
mod tests;
