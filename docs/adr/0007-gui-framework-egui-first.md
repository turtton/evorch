# ADR 0007: GUI framework: egui + egui_dock first, Floem limited to prototypes

## Status

Accepted (2026-08-29).

## Context

The earlier plan made Floem the first candidate for a docking prototype and egui + egui_dock the
fallback. The 2026-08 re-evaluation found:

- Floem's stable release is pre-1.0 and has no general-purpose docking API. Lapce, the main user,
  implements docking itself, and a panel-move panic was still open in 2026-06.
- egui_dock is actively released and provides tab move, resize, undock, floating windows, and
  layout persistence.
- Either choice is reversible because the workspace model is separated from the GUI framework
  (ADR 0005).

## Decision

- The first GUI candidate for v0.1 is egui + egui_dock.
- Floem is used only as a prototype for docking evaluation (mouse UX, dock and undock,
  multi-window, large transcripts).
- GPUI + gpui-component is watched as a longer-term candidate.
- The workspace model (split, tabs, panel, floating, window) is framework-independent and does
  not change.

## Rejected alternatives

- Floem as the first candidate. It has no general docking API and is pre-1.0.

## Consequences

- Large transcripts need a custom virtualized widget that is written without framework-specific
  code, so that a later switch remains possible.
- egui_dock's binary split limit is accepted; the initial three-pane layout uses nested splits.
