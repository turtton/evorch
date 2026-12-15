# ADR 0004: Separate provider type, provider profile, logical model, and API protocol

## Status

Accepted

## Context

Centring the system on one vendor's agent SDK prevents uniform handling of Claude, OpenAI, GitHub
Copilot, and others. Like pi, evorch treats providers as ordinary model providers and keeps the
layers separate.

## Decision

Four layers are kept apart:

```text
logical model → route → provider profile → API protocol
```

- **Provider type** is the vendor integration kind (for example anthropic, openai, github-copilot,
  openai-compatible).
- **Provider profile** is a credential instance of a provider type. One type can have several
  profiles, for example one personal and one business account.
- **Logical model** is an abstract model class (for example a "claude-class" model).
- **API protocol** is independent of the provider type.

Fallback order: the current provider profile first, then the same model with another profile,
then an alternative logical model. Session affinity keeps a task on the same profile, because
that is what makes the prompt cache work.

## Rejected alternatives

- Building the core on one vendor's agent SDK. It cannot handle several providers uniformly.

## Consequences

- Providers can be added or replaced easily.
- Each provider must declare its capabilities (prompt cache, reasoning, tool calling, compaction,
  streaming, transport).
- Authentication differs by provider type, so profile configuration is more complex.
