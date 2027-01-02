# ADR 0010: Extension architecture: small typed core, default plugins, domain transforms

## Status

Accepted (2026-08-29).

## Context

In pi, the oh-my-openagent (omo) subagent feature could not be extended or adjusted in practice.
A study of pi-mono, OpenCode V2, and omo found the structural causes:

- pi core has no subagent concept and no API to bind a separate session to the main TUI. Extensions
  must build replica UIs.
- There is no official API for a TUI side panel or persistent layout. omo supports only fixed
  toast and tmux-pane output.
- omo fills these gaps with internal singletons, so the extension boundary disappears. Only
  model, role, prompt, and tool can be changed.

OpenCode V2 shows that "a plugin-based core" means a small typed core plus default plugins. The core
owns state, schema, events, and hook contracts. Providers, auth, and agents are built-in plugins
that pass through the same registry and transform API as external plugins.

## Decision

1. The core is a small typed kernel that owns state, schema, typed errors, the event bus, and minimal
   operations. The session runner, event bus, and storage stay in the core.
2. Built-in and external extensions use the same API. Provider profiles, agent role definitions,
   tool registration, and UI region registration all go through typed transforms or registries.
   Built-in providers get no special treatment.
3. Subagent and session lifecycle events are a typed event bus exposed by the core. They are not
   left for extensions to implement, which avoids the pi/omo failure.
4. The UI is a separate extension boundary: a UI region registry in the workspace model.
   Timing and start condition are tracked in #2399 (judgment date 2027-01-09); the isolation method needs its own ADR before implementation.
5. Failures are not silent. Plugin load and transform failures go to the diagnostic bus and are
   shown as explicit errors.
6. Types and runtime do not evolve separately. A test checks that each hook trait is implemented
   where it is called.
7. Third-party dynamic plugins (WASM or another isolation method) come after v0.3. The design is
   plugin-based from v0.1 so that dynamic loading can be added later. The isolation method needs its
   own ADR. Timing and start condition are tracked in #2399 (judgment date 2027-01-09); the isolation method needs its own ADR before implementation.

## Rejected alternatives

- Extension APIs without lifecycle or UI hooks, which force extensions to use singletons (the omo
  approach).
- Dynamic plugin loading in v0.1.
