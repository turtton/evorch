# ADR 0013: Model catalog: hybrid of four sources

## Status

Accepted (2026-08-29). Amended on 2026-09-20 (see the last section).

## Context

The product document describes logical models, provider profiles, and capabilities, but it left
open where the model information comes from. Routing, capability checks, cost calculation
([ADR 0012](0012-metrics-architecture.md)), and the extensible model catalog
([ADR 0010](0010-extension-architecture-v2-style.md)) all depend on it.

Existing tools show the trade-offs. pi uses a static JSON file per provider. OpenCode V2 fetches
models.dev and transforms it. Codex OAuth filters the list on the client side by auth state.

## Decision

The catalog is a hybrid of four sources: built-in defaults for offline use, a startup fetch from a public catalog (models.dev) with a cache and fallback, provider discovery of "detected" models, and per-profile filtering for subscription providers. It is a domain transform under [ADR 0010](0010-extension-architecture-v2-style.md), and its price data is the cost source of [ADR 0012](0012-metrics-architecture.md). Implemented in `crates/catalog`.

## Amendment (2026-09-20): withdrawn ordering clause

The clause that lowered the routing priority of detected models whose attributes are not yet known is
withdrawn. Such models remain eligible for resolution. The declaration order of the candidates in
`routing.routes.<logical>` is authoritative, and the first candidate that passes the catalog check is
used. Session affinity keeps the pair (profile, concrete model), so a concrete-model override survives.
The pin falls back to the candidate walk only when it is no longer eligible.
