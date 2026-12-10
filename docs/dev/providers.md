# Claude and Cursor providers: compatibility and verification

The development part of [Claude and Cursor providers](../providers.md): provider error compatibility and verification records.

## Transient overload recovery

Streaming chat requests retry `server_is_overloaded` failures even when Codex
reports them as HTTP 400, including `response.failed` SSE events. The default
policy makes at most three attempts in total: the initial request, a retry after
250 ms, and a final retry after another 500 ms. If overload persists, the failure
includes the attempt count and the last provider error. Cancelling the run also
cancels pending retries.

Other HTTP 400 errors and authentication failures still fail immediately. Rate
limits retain their existing quota handling. Low-level `send` and `stream` calls
do not gain retries; recovery remains in the shared `send_streaming` path.

Responses API streams (Codex and `openai`) begin with HTTP 200, so failures that
arrive as `response.failed` or top-level `error` SSE events are classified by
their code. Both dialects accept the same event shapes: an `error` event may carry
`code`/`message` at the top level or nested under `error` (nested fields win), and
`response.failed` carries them under `response.error`. A `retry-after` entry in
`error.headers` (integer seconds or an HTTP-date, name matched case-insensitively)
is read the same way as the `Retry-After` header of an HTTP 429 response, which
now also accepts an HTTP-date. A delay too large to become a deadline (for
example `u64::MAX` seconds) is ignored, so it never reaches routing's cooldown
arithmetic. Only the Codex `rate_limit_exceeded` and `slow_down` codes carry an
SSE delay into the resulting error; no other code uses it. When a status is
synthesized, the error body keeps the code first: `code: message` when the event
has a message, otherwise just the code.

- `openai`: `server_error` is handled as an HTTP 500 server failure and retried,
  and `rate_limit_exceeded` is handled as a rate limit without a delay. Other
  codes remain HTTP 400 errors.
- Codex follows the classes of Codex CLI 0.166.0:

  | Code | Result |
  |---|---|
  | `rate_limit_exceeded`, `slow_down` | rate limit; the delay comes from `error.headers`, else from a "try again in N s/ms/m" hint in the message |
  | `server_error` | HTTP 500 (retried) |
  | `policy_capacity_unavailable` | HTTP 503 (retried) |
  | `server_is_overloaded` | HTTP 400, retried as described above |
  | `insufficient_quota`, `credit_balance_exhausted`, `organization_spend_limit_exceeded`, `project_spend_limit_exceeded`, `usage_not_included`, `usage_limit_reached` | HTTP 402, which routing treats as a quota failure |
  | `model_not_found` | HTTP 404 |
  | `context_length_exceeded` | HTTP 400; `ProviderError::is_context_window_exceeded()` identifies it (no runtime recovery yet) |
  | `flex_unavailable`, `invalid_prompt`, `cyber_policy`, `bio_policy`, `misalignment_policy_violation`, any unknown code | HTTP 400, not retried |

Semantic difference from Codex CLI: evorch ends the turn at the first failure
event. Codex CLI treats a top-level `error` event as terminal only for
`flex_unavailable` and `model_not_found` and otherwise keeps reading the stream;
evorch treats a top-level `error` with any code as terminal.

A `response.incomplete` with an unknown or missing reason finishes as
`Other`: executable tool calls are removed from the final response and logged
for diagnosis, so the runtime ends in Error without executing them or requesting
a continuation. Partial text, reasoning, and usage are retained. Known reasons
`max_output_tokens` (Length) and `content_filter` (ContentFilter) retain their
existing behavior, including tool execution when tool calls are present.

How each reason ends, next to Codex CLI 0.166.0 (the Responses wire is shared by
`openai` and Codex):

| Reason | evorch | Codex CLI 0.166.0 |
|---|---|---|
| `max_output_tokens` | `Length`; tool calls kept | `ResponseIncomplete` error |
| `content_filter` | `ContentFilter`; tool calls kept, not retried | `ContentFilter` error (retried) |
| `interrupted` | `Other("incomplete: interrupted")`; tool calls dropped, no continuation | completes with `end_turn = false`; the turn continues |
| unknown or missing | `Other("incomplete: <reason>")` / `Other("incomplete")`; tool calls dropped | `ResponseIncomplete` error |

Continuation after `interrupted` and a retry after `content_filter` are not
implemented.

The `usage` of a terminal `response.completed` / `response.incomplete` is
optional (Codex may omit it). A missing `usage` is not reported as zero: no
usage event or cache-reuse observation is recorded for that response, a
`ProviderUsageMissing` diagnostic is emitted once, and `ChatResponse` and
`RequestCompleted` carry `usage_reported = false` so the ledger (no cost), the GUI
(no billing, no latest-context size) and the runtime (estimate for context size,
budgets and the rules injection budget) never read the placeholder zeros as
measurements. Official compaction responses follow the same rule.

## OpenAI Chat Completions tool-result content

A single-text tool result is sent as a string, while a redacted result with its
following notice is sent as ordered text parts. What was and was not checked:

- OpenAI's Chat Completions type definition allows a tool message's `content` to
  be a string or a non-empty array of text content parts
  ([API reference](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)).
  This was confirmed through search results; the original page was not fetched.
- vLLM [issue #39614](https://github.com/vllm-project/vllm/issues/39614) is a
  related report about a model's chat template. It does not show that an
  endpoint rejected array content.
- Not checked: OpenRouter, Groq, DeepSeek, Mistral, Together, Fireworks, Ollama,
  llama.cpp, Gemini-compatible endpoints, xAI, Cerebras, OpenCode and
  Neuralwatt. No live endpoint was tested either.

Revisit this format if an endpoint is confirmed to reject array content.
