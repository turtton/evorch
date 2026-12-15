# CLAUDE.md — repository guide for Claude / chat-first agents

See `AGENTS.md` for the canonical working policy. This file mirrors
that policy for Claude-specific tool conventions.

- Target repo: `turtton/evorch`

## Reading order

1. The current GitHub Issue body (when working on an issue).
2. `AGENTS.md` (working policy baseline).
3. `docs/README.md` (index of the documents and the ADRs in `docs/adr/`).

## Hard rules

- Operating docs (`docs/`, `AGENTS.md`, `CLAUDE.md`): work directly on
  `main`; pull before edit, commit and push after each coherent change.
  Open a PR only if the operator explicitly asks.
- evorch code changes (`crates/` etc.): work in a worktree and open a PR;
  do not work directly on `main`.
