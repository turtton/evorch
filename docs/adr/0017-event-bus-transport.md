# ADR 0017: Event bus transport fixed to in-process tokio broadcast

## Status

Accepted (2026-08-29). Partly superseded by [ADR 0045](0045-single-core-and-client-protocol.md):
the event bus is limited to the core process, and clients receive protocol events instead.

## Context

The architecture left the transport of the event bus open. In v0.1 all subscribers (GUI panes,
session storage, metrics aggregation) run in one process on one Tokio runtime. [ADR 0012](0012-metrics-architecture.md)
keeps raw events in memory and persists only aggregates. The transport choice affects the
subscription API and the event schema, so it had to be fixed early.

## Decision

- The v0.1 transport is an in-process Tokio broadcast channel. The capacity is set by the consumer.
- A slow receiver loses the oldest events. It detects the loss through a lag count.
- Each lag episode produces one warning and one subscriber-lag fault event, so that the GUI and the
  diagnostics can see slow consumers. Further lags in the same episode are logged at debug level.
- The fault event is emitted at most once per episode. Re-emitting it without that limit can push
  the receiver's own events out of the buffer and loop forever.
- Events are self-describing tagged JSON with a schema version. A distributed transport can later
  be added as a gateway subscriber that bridges serialized events to an external transport. The event
  types and the subscription API do not change.
- The schema version is the single gate for compatibility. New categories and variants are added
  backward compatibly, and a breaking change raises the version with an acceptance period for the old
  version.

## Rejected alternatives

- A distributed broker in v0.1. It adds latency, operating cost, and ordering complexity while the
  process is single. It is introduced only if the single-process setup changes.

## Consequences

- Subscribers use one common receiver API.
- The subscription API stays stable under a future distributed transport, as long as the versioned
  schema is kept.
