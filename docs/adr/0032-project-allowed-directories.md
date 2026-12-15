# ADR 0032: Deliver project allowed directories to the runtime and to agents

## Status

Accepted (2026-10-13). The policy keeps the stable system-prompt prefix of
[ADR 0003](0003-cache-first-context-engine.md) while allowed directories change during a thread.

## Context

A project can register directories outside its repository root as allowed directories, each with a trust state.
The GUI can add, show, and trust them. At the time, the runtime received only the project root and the project
trust. The system prompt did not list allowed directories, so the agent did not know they existed. The shell sandbox
did not mount them. Rule discovery stopped at the root.

Allowed directories can change during a thread. Rewriting the system prompt at each change would break the sent
prefix and discard the thread's prompt cache.

## Decision

- Only approved (trusted) allowed directories are passed to the runtime. An unapproved directory is not mounted, not
  listed in the prompt, and its instruction files are not read. Trusting a directory both grants access and allows
  reading the instruction files below it. There is no state in which contents are visible but untrusted.
- Access follows the role. Roles with write permission get read-write; others get read-only. There is no special
  case by run kind, because isolated workspaces were removed ([ADR 0031](0031-remove-isolated-workspaces.md)).
  Reviewers can run shell, so their allowed directories are read-write too. Their read-only operation is a
  prompt instruction, not a technical enforcement.
- The shell sandbox builds its mounts from the current list on each command. A change applies from the next
  command. Background shell jobs keep the mounts they started with until they end.
- At run start, the current list (paths and access) is placed in the run's system message as a section next to the
  workspace note. This is the run's stable prefix. Later changes do not rewrite that system message, and restore does
  not rewrite it either. A delegated child run starts with the list current at its own start.
- A change during a run is appended to the history at the next turn boundary, as a `[workspace update]` message that
  lists the added, removed, and changed entries. This uses the same path as rule injection. The sent prefix is unchanged,
  so the cache survives. Enforcement applies from the moment of the change. The notice only keeps the agent from acting
  on an old list. The last list sent is stored in the run snapshot ([ADR 0027](0027-restore-contract.md)). On restore,
  the difference from the stored list is appended the same way.
- On compaction, the system message and tools stay unchanged as the cache contract requires. The current list is written
  into the compacted history, and it becomes the new "last list sent".
- Instruction files and repository skills are loaded only from the project root at startup. Those in an allowed directory
  are loaded when a tool first touches a path inside a trusted allowed directory. Their rules are appended to the history,
  once per run, under the instruction budget. Repository skills in such a directory are listed, and `skill_load` can read
  them in that run. Shell command arguments are not inspected for paths; only the working directory counts.
  Each rule from an allowed directory is injected once per run within the instruction budget. The project-root rules
  have no such record yet and are re-injected on each tool round-trip that touches their path; whether to change that is
  not decided here.
- Exception: after a compaction or fork that replaces history, the next touch of an allowed-directory path injects its
  rules once more, because the summary dropped their text (2026-10-15).

## Consequences

- Adding an allowed directory does not lose the cache of a running thread. Only the appended suffix grows.
- A directory first used mid-thread appears only in history, not in the system prompt.
- Changes made in an allowed directory do not appear in the project-root diff panel.
- Instruction files in an allowed directory are read only after the agent first touches that directory. Earlier decisions
  rely on the root instructions alone.
- The cache contract requires end-to-end tests: earlier wire prefixes stay intact after a mid-thread change, and the
  prefix established after the change is reused on the next turn.

## Resolved question

Whether the same access rules also apply to direct file tools (`read`, `grep`, `write`, `edit`) was decided in
[ADR 0033](0033-file-tool-path-boundary.md). Those tools use the same list as the shell sandbox.
