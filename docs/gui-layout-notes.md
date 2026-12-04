# GUI layout notes: dock lists

This file holds the detail on list height and paging. The overall UI rules (colour, spacing,
type, panes, components) are in [`ui-design-guidelines.md`](ui-design-guidelines.md), whose
"ペインとレイアウト" chapter points here instead of repeating this.

Short notes on how the dock's list tabs (Config file, Artifacts, Self improvement drafts,
Memory, Lanes, Usage / Context, Evaluations, Execution, Pull requests) use height and load
pages. The code is in `crates/gui/src/core_client/features/layout.rs`.

## Height

- A tab that fills its pane gives its list the height the pane has left at the list, minus
  what is really drawn after it (a detail, hint lines, an "omitted" row, a heading). With
  nothing after the list, the list runs to the bottom of the pane. No fixed share of the pane
  is used.
- The height of what follows is measured from its normal drawing and kept for the next
  frames. It is not measured by drawing it twice, and a resize or a detail that arrives does
  not drop it back to the least list height (64 pt) once it is known.
- The least list height is 64 pt. If what follows is taller than the rest, the list keeps
  that height and the window scrolls. Selecting an item scrolls its detail into view once.
- Outside a pane (the stacked column, modals) the lists keep their own upper bound
  (240 pt, or what the modal passes).
- In the Pull requests tab the content of the selected pull request is not held at 120 pt or
  60 % of the tab: it takes what the suggestions below it leave. The bar in the conversation
  keeps its own 120 pt / 40 % bound.

## Pages

- The wire does not change: the page size, the cursors and the refresh rules stay as they
  were. Which rows are shown is a local, non-persistent choice of the GUI (`ListWindow`).
- Rows already read are shown by steps (about a screenful and two rows each) when the end of
  the list comes into view. Only when every row read is shown, and the core has a next page,
  is that page asked for, once. There is no "load more" button.
- The end of a list says `Loading…` only while a page is asked for or being read, and
  `End of list` only when everything was read. A failed read shows its reason and a Retry or
  Refresh button, and is not asked again by drawing.

## Explicit controls that stay

- Sidebar `See more`: a tree of loaded rows where the user decides which family or lead is
  expanded; doing it automatically would push other branches away.
- Thread search `Search more`: it gives a stopped scan a new budget.
- The Plan panel's `Newer changes` / `Older changes` switch between pages of history; they do
  not add to one list, so they are not part of this.
