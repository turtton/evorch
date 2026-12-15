# ADR 0031: Remove isolated workspaces and workspace snapshots

## Status

Accepted (2026-10-13). This replaces the `workspace_mode` of the run configuration, the git worktree backend, the
official use of isolated workspaces, and the git snapshot undo and redo. It closes the open question of the default
policy for parallel writes raised in [ADR 0025](0025-agent-experience-evaluation.md).

Amended on 2026-10-15: the rule that refused write tools while a shell job of the same run was running was removed on
the user's decision. Write tools now run while such jobs run.

Note (after PR #1346): the team-task removal made the statement about team-task progress and checkpoints obsolete.
The durable task progress and checkpoints of [ADR 0026](0026-durable-execution-substrate.md) remain.

## Context

An isolated workspace created a git worktree per delegated run and ran the run inside it. Its effect was narrow:

- The main orchestrator always worked in the shared checkout. Only the delegate tool's optional argument chose isolation,
  and the default was shared. The runtime itself chose isolation only for the old supervisor's Reviewer.
- File tools ran outside the sandbox, so an absolute path reached the original checkout. Children of an isolated run were
  bound to the project root, not to the parent's worktree.
- The mode touched about forty runtime files and about ten GUI files (restore, escalation, cancellation, merge, display).

In practice, workers and orchestrators already create worktrees inside the project (for example `.worktrees/<name>`) and
work there. The sandbox mounts the project root read-write, including the git common directory, so `git worktree add` works
inside the sandbox.

Separately, every write tool call took a project-wide lock and took a snapshot, to support run-level undo and redo. Shell
commands cannot be classified as reads or writes in advance, so even read-only commands waited for the lock. Long-running
background shell jobs kept the lock, so waits were common. Finer lock granularity would still leave waits inside one worktree.

## Decision

Isolated workspace mode is removed.

- Every run shares the project root and the allowed directories ([ADR 0032](0032-project-allowed-directories.md)).
- The runtime does not create worktrees, does not require them, and does not clean them up. The agent decides whether to use
  one, where to put it, and when to remove it, following skills and prompts. A worktree must lie under a location the sandbox
  mounts read-write: inside the project root or inside a writable allowed directory.
- Splitting parallel writers into separate worktrees is the responsibility of the prompts and skills. The rule against
  unisolated large parallelism from ADR 0025 is enforced there, not by the runtime.
- Workspace snapshots, the project-wide lock, undo and redo, and the lock holder and wait events are removed. Recovery is by git
  (commit, branch, discarding worktrees). The whole-workspace capture and restore used by the benchmark record and replay stays.
- The old PR delivery supervisor is removed, including the path that launched an isolated Reviewer. Thread goals
  ([ADR 0028](0028-thread-goals-and-completion-checks.md)) replace it. The durable task handling inside the supervisor
  (stale detection, task admission and retry, and goal-level budget aggregation) went with it. It only walked the goal
  ledger, which only the supervisor created, so it was not moved elsewhere. Durable task progress and checkpoint records
  that do not depend on the supervisor remain ([ADR 0026](0026-durable-execution-substrate.md)). The reviewer result tool of
  the old path (`submit_review`, `ReviewResult`) is removed with the reviewer privilege; thread goals use `submit_goal_review`.
  The review round limit remains, because thread goals use it too.
- Naming: the shell argument `sandbox_access: "isolated"` means "inside the sandbox boundary". It is not related to isolated
  workspaces and must not be removed with them.
- No migration layer. Old databases open by skipping rows the storage cannot restore, with a warning.
- Direct file tools were given the same path boundary as shell in [ADR 0033](0033-file-tool-path-boundary.md).

## Rejected alternatives

- Finer lock granularity by worktree or cwd. Waits inside one worktree would remain, and the snapshot cost would stay.
- Keeping isolated mode as an opt-in. It was used too little to justify the code that restore, escalation, and merge depend on.

## Consequences

- Shell lock waits disappear. Parallel workers no longer wait for each other's test or CI commands.
- The runtime does not prevent two runs from writing to the same checkout concurrently. Preventing that is the job of the
  worktree practice.
- Uncommitted edits can no longer be undone one step at a time inside evorch.
- Restore ([ADR 0027](0027-restore-contract.md)) no longer deals with worktree state.

## Open questions

- Rule discovery inside a worktree placed in the project. Rules are collected from the root to each directory on the path, so
  a copy of AGENTS.md in a nested worktree is injected as a nested rule. Whether to treat a nested git worktree as the start of
  rule discovery is undecided.
- Whether the worktree procedure should be shipped as a built-in skill or prompt.
- The resolved question on direct file-tool path limits is decided in [ADR 0033](0033-file-tool-path-boundary.md).

## Related

- [ADR 0021](0021-bwrap-linux-sandbox.md), [ADR 0025](0025-agent-experience-evaluation.md), [ADR 0026](0026-durable-execution-substrate.md),
  [ADR 0027](0027-restore-contract.md), [ADR 0028](0028-thread-goals-and-completion-checks.md), [ADR 0032](0032-project-allowed-directories.md),
  [ADR 0033](0033-file-tool-path-boundary.md)
