# ADR 0051: Thread-scoped read-only directories, so that investigation agents can read self-improvement drafts

## Status

Accepted (2026-10-21). It sets a route for the self-improvement investigation to read drafts without loosening the sandbox,
within the self-improvement loop (see [design-rationale](../dev/design-rationale.md)).

## Context

Self-improvement drafts are stored outside the project root and outside the sandbox. An investigating agent needed an
`unsandboxed` approval for each read ([ADR 0033](0033-file-tool-path-boundary.md)), which blocked the investigation when
several drafts existed. The user did not want a dedicated read tool for drafts, because tools widen the role's permission
surface ([ADR 0002](0002-role-capability-boundaries.md)). Making the project's allowed directories wider for drafts would be
too broad for a permanent permission ([ADR 0032](0032-project-allowed-directories.md)).

## Decision

- A thread holds a list of extra read directories. The list is persisted with the thread record. The GUI declares it, and the
  runtime reads it when starting a run.
- At run start, the list is added as read-only mounts to the shared boundary of [ADR 0033](0033-file-tool-path-boundary.md). Both the
  shell's bind mounts and the file tools' checks use it, so reads succeed without escalation.
- The list is always read-only, whatever the role. A role with write tools gets no write access through it.
- The system message shows these directories in the allowed-directory section, marked read-only, in the same form as
  [ADR 0032](0032-project-allowed-directories.md).
- Comparison with ADR 0032:

  | | Allowed directories (ADR 0032) | Thread read directories (this ADR) |
  |---|---|---|
  | Scope | project | thread |
  | Access | follows the role | always read-only |
  | Set by | user, in the project dialog, with trust | a specific GUI action |

  This list does not replace ADR 0032's list. Both enter the boundary. Where a project allowed directory coincides with or contains a
  thread directory, the read-only mount applied later wins.

- Inheritance: child runs, escalation targets (as a copy), and forks and rewinds inherit the list. Other threads and other projects do not.
  The list survives archiving and disappears with the thread record. On restore it is declared again from the thread record. The restore
  descriptor carries no permission ([ADR 0027](0027-restore-contract.md)).

### Safety rules

- `/` and the home directory are rejected. Scratch, tool output storage, and the project root (with its ancestors, the same directory, and
  its descendants) are excluded, so that a read-only label never misrepresents a writable area. The GUI prechecks, and the runtime rechecks
  with the actual scratch location.
- Symbolic links are judged by their resolved target. The canonical path is recorded at run start, and on Unix the device and inode too. The
  check repeats at each bind construction and each file-tool boundary lookup. A changed or missing target is excluded fail-closed. A swapped
  target never becomes a new allowed root. Behaviour of the normal read-only binds and of project allowed directories does not change.
- Limits: the check is not pinned by file descriptors. A race between the check and the open, a shell already running when access is withdrawn,
  and inode reuse are not guaranteed against.
- The database is excluded. If the live database file, or its WAL and shared-memory files, lies under a draft directory, creating the thread and
  redeclaring it reject that directory, and the runtime protects the store's database location. Reading the database is the job of the
  read-only inspection path.

### Out of scope

- Not a live path (not changed during a running run). The list is read when a run starts, and changes apply to new runs.
- No new tool. Only the existing read paths widen.
- No external submission. Creating GitHub issues from drafts follows [ADR 0011](0011-release-and-diagnostics-ops.md). This ADR permits reading only.

### GUI

The self-improvement pane has a button that creates a triage thread. It creates the thread, grants the draft directory as a read-only extra
directory, and prefills the input with an investigation template. The user sends the message. The template asks for a Japanese report with an
English-header table (up to 100 rows, following the current status filter). The thread header shows a badge for read-only directories.

## Consequences

- Investigating agents read drafts without approval prompts. The content of drafts enters the agent's context, so draft text is treated as untrusted
  external input.
- Write permission does not grow. Fixing a draft uses the existing escalation path ([ADR 0033](0033-file-tool-path-boundary.md)).
- Because the list follows the thread, the fork, rewind, and escalation paths must pass it on, and tests fix that. The same tests must show that it does
  not leak to other threads or projects.
