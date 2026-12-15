# ADR 0023: OTel attribute conventions: partial gen-ai semantic conventions, evorch.* extensions, mapping layer

## Status

Accepted (2026-08-30). Refined on 2026-09-03 when the metrics and span slices were implemented (see
Consequences).

## Context

[ADR 0012](0012-metrics-architecture.md) set the metrics architecture, but the naming of attributes
was undecided. The subagent and delegation metrics were important, and the gen-ai semantic conventions
were the question.

Research before the decision found:

- The gen-ai registry defines agent and operation attributes and tool attributes. It has no notion of
  task, stable run ID, agent role, delegation depth, or branch. Its hierarchy is expressed by trace
  parent-child relations, and its aggregation by attributes.
- A correction on 2026-09-03: the agent-invocation metrics mentioned in the first research belong to the
  extension repository, not to the pinned semantic-conventions release v1.37.0. That release defines five
  gen-ai metrics only. The `gen_ai.system` attribute is deprecated there.

## Decision

1. **Partial adoption.** Standard `gen_ai.*` attributes follow the registry. Observations the registry
   lacks use an `evorch.*` namespace.
2. **Signals.** Metrics and spans. Logs of raw SSE or message bodies are out of scope, consistent with
   [ADR 0012](0012-metrics-architecture.md). Span export is sampled and bounded.
3. **One mapping layer.** The internal event schema keeps the domain vocabulary. Conversion to `gen_ai.*`
   and `evorch.*`, span boundaries, and parent links are done in one mapping layer. Producers do not call
   the OpenTelemetry crate directly. Splitting into separate crates is deferred.
4. **Metrics attribute whitelist.** The set of metrics attributes is closed. Values come from closed
   domains, with unknown values folded into "other". Model and profile names are allowed only from a
   bounded registry fixed at initialization, which comes from the configured profiles. Session, task,
   run, and other ID attributes are never metrics labels (high cardinality). They appear only on spans,
   where they correlate. The delegation depth and role are the only structural evorch axes.
   Deliberate omissions: the deprecated system attribute, server address, and finish reason.
5. **Two slices.** Metrics export first, then span export, which depends on the mapping layer.
6. **Pinned version.** The mapping table names the semantic-conventions release it targets (v1.37.0).
   It is not updated automatically. A version bump is a deliberate step: review the release diff, update
   the table, and re-verify.
7. **Verification.** Golden tests of the mapping layer use pinned fixtures. A cardinality guard in CI
   enforces the whitelist and blocks IDs from metrics. Each slice's definition of done includes a minimal
   OTLP end-to-end check.

Spans (implemented 2026-09-03): a stateful span mapper builds a fixed tree: a session span at the root,
run spans whose parent is the parent run's agent span, and under each agent span the request and tool
spans. Run identifiers reach the providers and tools through explicit boundary contexts. Span
attributes are limited by a closed whitelist and by raw-content denylists. Admission is controlled at one
point, by sampling, per-run and global in-flight limits, a window limit, attribute caps, and eviction of
long-lived spans, so that only complete trees are exported. Unmappable events are recorded as typed drops
with rate-limited warnings.

## Rejected alternatives

- Putting the delegation hierarchy into span attributes. It is expressed by trace parent-child relations.
- Using the extension repository's agent metrics as if they were in the pinned release.

## Consequences

- Changes to the standard are confined to the mapping layer. The internal event schema is not
  affected.
- The structural evorch axes are for metrics aggregation, such as token use per role and latency per
  depth.
- The self-improvement feature uses the same local aggregation, which includes the delegation axes.
- Open: the mapper is not yet subscribed to the event bus at runtime. That wiring waits for the config
  activation path in [ADR 0014](0014-config-architecture.md).
