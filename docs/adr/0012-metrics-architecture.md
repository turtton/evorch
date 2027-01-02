# ADR 0012: Metrics architecture: OTel API, bounded in-memory buffer, downsampled SQLite, optional OTLP export

## Status

Accepted (2026-08-29).

## Context

The product document defines cache metrics and usage entities, but collection, storage, and cost
calculation were undecided. OpenAI Codex's SQLite problem showed the risk. Its TRACE sink wrote every
SSE and WebSocket event to SQLite, so the database grew without bound. WAL checkpoints never ran, and
freed pages were not reclaimed. OpenCode, Cursor, and Claude Code had similar problems. The root cause
is not SQLite. It is the combination of persisting raw high-frequency events and no implemented
retention policy.

## Decision

Collection:

- Use the OpenTelemetry Metrics API as the instrumentation vocabulary. Do not build an own metrics
  framework.
- Measure tokens per second, time to first token, and streaming throughput from the event bus.
- Calculate cost from a per-model price catalog (input, output, cache-read, cache-write) × actual
  usage. Aggregate per session, task, agent run, and profile. Subscription providers show "$0 plus
  an estimate of plan use" instead.

Storage:

- A bounded in-memory ring buffer holds raw high-frequency data. Raw high-frequency data is never persisted.
- A single writer persists downsampled aggregates (for example one-minute buckets per
  provider and model), in batches. Per-request usage records are also persisted, in the `usage_requests`
  table (migration v14 and later).
- Metrics and raw logs are kept apart. Raw SSE, tool output, and full prompts are never written to
  the metrics database.
- Hard limits apply everywhere: the size of one event, one session, one day, the WAL, and the
  database.
- The WAL is bounded (checkpoints and incremental vacuum on retention). The log database and its WAL
  are excluded from the watchers and telemetry sinks, so they cannot observe themselves.

External export:

- OTLP export is an optional feature. It is an additional sink, not a replacement for local
  downsampled storage, which the GUI, self-improvement, and data ownership need.

## Rejected alternatives

- Persisting raw high-frequency events, as Codex did.
- Moving all storage to an external system. Local downsampled storage is still needed.

## Consequences

- The downsampled metrics table is part of the storage model.
- The price catalog is the same source as the model catalog (ADR 0013).
