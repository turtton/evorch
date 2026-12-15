# ADR 0001: No fixed workflow

## Status

Accepted

## Context

Typical coding agents build their core around a fixed state machine such as
`Explore → Plan → Execute → Review → Fix`. The requests evorch must serve (investigation,
implementation, bug analysis, code review, design consultation, documentation, repository
exploration, refactoring, comparison, simple questions) vary too much for one fixed flow to be
the best fit.

## Decision

- Do not adopt a fixed workflow. Each request enters an intent gate that chooses an execution
  shape: Direct (a single run) or Coordinated (an Orchestrator builds the agent topology
  dynamically from the required capabilities).
- Entry uses a local keyword rule to detect clearly single-task requests and start a Worker
  directly. Without such a match, an Orchestrator starts. The default is Orchestrator; the
  fail-safe is on the Orchestrator side.
- A Direct run that finds the work spans several modules, needs dependency research, or should
  run in parallel may escalate. It records a structured handoff memo, becomes terminal, and a new
  Orchestrator root run starts. The workspace moves to the new run only after the old run is
  terminal, under exclusive ownership.

## Rejected alternatives

- A fixed state machine for every request. The request types vary too much for one flow to be
  optimal.

## Consequences

- The agent composition can match the kind of request.
- The Orchestrator decides on its own when to start subagents, based on capability boundaries and
  delegation value.
- Task tracking and reproducibility rely on the event log and session persistence instead of a
  fixed flow.
