# ADR 0020: Canonical message normalization and conversion for OpenAI, Anthropic, and OpenAI-compatible

## Status

Accepted (2026-08-29).

## Context

[ADR 0004](0004-provider-routing-separation.md) separated provider type from API protocol, but the
normalized message format between the wire formats and the agent kernel was undecided. The three v0.1
providers (OpenAI, Anthropic, OpenAI-compatible) must share one trait, which needs a canonical format
and two-way conversion. This also settles the open question of whether v0.1 supports exactly these
three providers.

## Decision

- A canonical message has a role (system, user, assistant) and content blocks (text, reasoning,
  tool use, tool result). Usage is recorded as the raw values the provider reports, with cache-read
  and cache-write counts. The finish reason keeps unknown values as an "other" value.
- One async provider trait with `send` and `stream` methods. Credentials are injected on each call and
  the client does not hold them ([ADR 0008](0008-threat-model-phased-adoption.md)).
- Known one-way losses are documented, not hidden:
  - The system prompt is hoisted to a top-level field in Anthropic's API.
  - Anthropic's tool result is a block inside a user turn. The error flag has no OpenAI wire field,
    so it is lost on egress and restored as false on ingress.
  - Reasoning blocks exist only in Anthropic's assistant turns. OpenAI chat completions have no
    reasoning field, so reasoning is omitted on egress.
  - Anthropic requires `max_tokens`. A missing value falls back to a fixed default.
  - Anthropic's usage arrives in two events, and the interpreter merges them.
  - OpenAI has no cache-write count, so it is always zero.
- Usage is emitted exactly once per send or stream completion. Stream timeouts are connect and read
  timeouts, not a total timeout, because a total timeout would kill long streams.
- Errors are classified by kind (rate limited with a retry-after value, HTTP status, timeout, invalid
  SSE or JSON, request error). An in-stream error from Anthropic maps to an HTTP 400 error.
- The v0.1 providers are these three. The OpenAI-compatible client shares the chat completions wire
  and takes its base URL and label from the constructor. Subscription providers are deferred to a
  later re-evaluation.

## Consequences

- A new provider needs only ingress and egress conversions to the canonical message. The trait does
  not change.
- Verification uses recorded wire fixtures and mock servers, not live APIs ([ADR 0015](0015-verification-two-layer.md)).
