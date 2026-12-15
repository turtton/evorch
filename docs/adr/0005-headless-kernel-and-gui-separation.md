# ADR 0005: Headless agent kernel and GUI separation

## Status

Accepted. The GUI framework choice is superseded by [ADR 0007](0007-gui-framework-egui-first.md).
Partly superseded by [ADR 0045](0045-single-core-and-client-protocol.md), which reaffirms the
separation.

## Context

If the GUI is the centre of the architecture, every change of GUI framework touches everything.
The first GUI candidate was still under evaluation, so the design needed a framework-independent
middle layer.

## Decision

The layers are:

```text
Agent kernel → UI event bus → workspace model → GUI renderer
```

- The agent kernel is headless and is the runtime core.
- The GUI only subscribes to the event stream.
- The workspace model and layout are framework-independent data.

## Consequences

- The GUI framework can change without changing the workspace model or the UI event bus.
- Semantic UI operations that an agent uses are implemented on the workspace model.
