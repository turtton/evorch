# ADR 0029: Presenting artifacts in a conversation (images and HTML mockups)

## Status

Accepted (2026-10-09). Amended on 2026-10-18 and 2026-12-12 by [ADR 0034](0034-browser-engine-split.md); on
2026-10-22 by [ADR 0038](0038-image-generation.md).

- 2026-10-18 (ADR 0034): HTML preview and interaction moved to the CEF OSR pane, and snapshots are taken with CEF.
- 2026-10-22 (ADR 0038): `render_artifact` accepts files under scratch, and images that an HTML file references by a
  relative path are embedded at import.
- 2026-12-12 (ADR 0034): an HTML card shows a larger clickable still image that becomes live in place when pressed.
  The earlier statement that interactive HTML is not shown in the conversation is replaced by this revision.

## Context

In UI discussions, the user and the agent agree on mockups by looking at images and HTML together. An agent must be
able to post arbitrary images or HTML into the conversation, similar to canvas tools.

Some parts already existed: image content and attachments in the composer, an opt-in headless browser feature for
screenshots, an external-browser opener, a visual worker category, and a multimodal looker. But tool results carried
only text, the transcript had no artifact item, and the GUI could not draw HTML.

[ADR 0002](0002-role-capability-boundaries.md) defines roles as permission boundaries. The design adds no new role.
Tools are granted by the existing mechanism that gives extra tools by runtime-derived category and root status.

## Decision

- Creating and presenting are separate permissions.
  - `render_artifact` saves a file from the workspace or scratch, at its content at call time, into an artifact store and
    returns an artifact id. For HTML, a headless browser takes a snapshot. Several viewports may be requested. It does
    not post to the conversation.
  - `present` takes artifact ids with a title and caption and shows them in the conversation.
- Presentation belongs to the conversation owner. A subagent creates artifacts and returns their ids; the Orchestrator
  presents them. A subagent does not post into the conversation directly.
- Grants: `render_artifact` goes to the visual category workers and to the root worker of a conversation. `present` goes
  only to the root worker of a direct run and the root orchestrator. The runtime decides category and root status, not
  the model's input. Roles other than these get neither tool.
- `present` accepts only artifacts that belong to its own run tree ([ADR 0022](0022-parent-child-tree-addressing-and-nested-delegation.md)).
  Artifacts from another thread are rejected.
- Artifacts are stored content-addressed when rendered, so earlier versions survive overwrites. Presentation is recorded
  as an event and is shown again on thread restore ([ADR 0027](0027-restore-contract.md)). After compaction, a reference
  text remains.
- A size limit applies, and secret scanning runs before storage.
- HTML rendering is offline (`file://` only, no network). The conversation shows a static snapshot card. Opening the file
  in an external browser is available. Embedding a webview in the egui UI was not adopted at the time.

## Consequences

- Mockups can be shown and agreed in the conversation.
- Presentation rights stay with the conversation owner, so subagent results pass through the Orchestrator, which knows
  what the user saw.
- HTML is mostly static snapshots, so interaction needs an external browser or the browser pane.
- Artifact storage and its size management are new responsibilities.
