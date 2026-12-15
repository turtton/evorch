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

The catalog is a hybrid of four sources:

1. **Built-in defaults** for the main models (context window, output limit, tool calling, reasoning,
   cache support, and prices). They keep evorch working offline.
2. **Fetch at startup** from a public catalog such as models.dev, with a cache and a fallback to
   the built-in defaults when offline.
3. **Provider discovery.** Providers that list models through an API add models that the catalog
   does not know yet, as "detected" models.
4. **Dynamic filtering for subscription providers.** The models available depend on the auth state, so
   the catalog is filtered per profile.

The model catalog is a domain transform under [ADR 0010](0010-extension-architecture-v2-style.md),
so built-in and external definitions use the same registry. The price catalog is the same source as
the cost calculation in ADR 0012.

## Amendment (2026-09-20): withdrawn ordering clause

The clause that lowered the routing priority of detected models whose attributes are not yet known is
withdrawn. Such models remain eligible for resolution. The declaration order of the candidates in
`routing.routes.<logical>` is authoritative, and the first candidate that passes the catalog check is
used. Session affinity keeps the pair (profile, concrete model), so a concrete-model override survives.
The pin falls back to the candidate walk only when it is no longer eligible.

## Consequences

- Routing resolves a logical model through the catalog's availability, cost, and capability data.
- Offline start and stale data are handled by falling back to the built-in defaults.
