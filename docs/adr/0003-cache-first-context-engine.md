# ADR 0003: Cache-first context engine

## Status

Accepted

## Context

Prompt cache hit rate is often treated as a later optimization. evorch aims for a high hit rate
like pi's and treats the cache as part of runtime correctness and health.

## Decision

- The stable prefix (system prompt, role definition, tool schema, project instruction snapshot,
  skill snapshot, memory snapshot) is never regenerated on each turn. It changes only through an
  explicit refresh.
- Only append-only context (user, assistant, tool messages) is added during a turn.
- Each request records expected cacheable tokens, actual cache-read tokens, and the hit ratio.
- A sharp drop in the hit ratio is reported as a `CacheRegression` diagnostic.
- Long command waits use a cache-aware wait so that the cache TTL does not expire during the wait.
- Compaction is a control-flow primitive that the agent calls on its own judgement.

## Consequences

- The hit rate must be measured continuously.
- Compaction must work with provider-specific implementations and with the abstraction.
