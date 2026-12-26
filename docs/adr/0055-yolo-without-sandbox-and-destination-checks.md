# ADR 0055: `yolo` runs the agent shell without the sandbox and Web tools without destination checks

## Status

**Accepted** (2026-12-26). It changes what `sandbox.escalation_approval = "yolo"` means. It amends
[ADR 0021](0021-sandbox-and-credential-isolation.md), [ADR 0033](0033-file-tool-path-boundary.md),
[ADR 0039](0039-code-execution-tool.md) and [ADR 0052](0052-macos-seatbelt-tool-sandbox.md) for
`yolo` only. `auto`, `user` and `off` are unchanged.

## Context

`yolo` only skipped the review. The agent shell stayed in bubblewrap or Seatbelt unless each call
asked to leave it, and `web_fetch` and `web_search` kept every NetworkGuard check. A user who
chooses `yolo` wants no such boundary for those tools.

## Decision

In `yolo`:

- Every agent `shell` command runs on the host, on the path of an approved `unsandboxed` call,
  whatever its `sandbox_access`, commands started from `run_js` included. It has no CPU quota.
  `network` and `unsandboxed` still need a justification.
- `web_fetch` and `web_search` skip two NetworkGuard checks: forcing HTTPS (plain HTTP is no longer
  upgraded or refused) and blocking link-local, CGNAT and `fe80::/10` addresses.

Nothing else changes: the `http`/`https` scheme restriction on every hop, DNS pinning, at most 10
redirects, the refusal of POST redirects, the 5 MiB body limit, timeouts and not using environment
proxies; tool policy `Deny` and `Ask`; role capabilities and disabled Web tools; redaction and the
known-credential checks; the upload boundary, the 32 MiB limit and the file input confirmation; the
file tools' path boundary (leaving it still needs `sandbox_access: "unsandboxed"` and a
justification); the browser proxy, CDP Fetch and the MCP host guard. Helper processes (`git_diff`,
LSP, the comment checker, video, the `run_js` worker) stay sandboxed, as do the Planner's scratch
confinement, eval replay and benchmarks. A run still fails to start when no sandbox can be built.

### Which settings judge a call

The mode is the effective one of the thread the run is bound to (its own setting, else the global
one), read per call. One invocation uses one reading:

- An `isolated` shell start asks the gate once (`ShellEscalationGate::runs_without_sandbox`).
- A `network` or `unsandboxed` start, and stdin or close of a host job, get the approval and the
  route from the same decision: in `yolo` the gate answers `ApproveWithoutSandbox`. A reviewed or
  human approval is voided, as before, when the settings change while it is pending. The
  network-only sandbox variant is built only after an ordinary `Approve` of a `network` call.
- A reviewed Web call follows the settings it was reviewed under, which are rechecked before
  dispatch. A Web call allowed by tool policy, directly or by the user's answer to `Ask`, reads the
  settings at dispatch, after any wait.
- Settings that cannot be read, and gates that have no such mode, keep the sandbox and the checks.

A job started on the host keeps running after the mode changes; its stdin and close are judged by
the mode in effect at that time. A job started in the sandbox stays there.

### Confinement is per executor and per call

A run confined with `ToolExecutor::deny_host_access` shares the `Shell` tool, and with it the gate
and the job table, with executors that are not confined. The executor therefore stamps
`host_access_denied` into every call context. Such a call never asks the gate to leave the sandbox,
keeps every destination check, and cannot send input to, or close, a host job another executor
started.

### Destination checks are passed per call

`ToolExecutionContext` carries `DestinationChecks`, `Enforced` by default. Only
`PreparedToolCall::with_web_destination_checks`, used by the agent loop for a call it has admitted,
relaxes them; `validate_call` and `execute` put them back, and the executor keeps `Enforced` for
every tool but `web_fetch` and `web_search`. A direct executor call is therefore always `Enforced`.
The guard takes the choice as an argument of one request, so a shared guard holds no relaxed state.
`web_search` puts it into `SearchOptions`, which the primary and the fallback provider both receive,
and both guarded transports (the keyless MCP one and the Responses API one) pass it to the guard.

The existing access decision of a Web call is recorded as before; relaxing the checks adds no second
record.

## Alternatives considered

- A task-local scope around the Web tool: it reaches any request made inside the scope, so a nested
  or later-added use of the guard would inherit it silently.
- A settings token carried through `ShellExecutionContext`: it needs a token type across crates to
  say what one decision value says.
- A new mode: it would leave `yolo` half-open and add settings, migration and UI.

## Consequences

- A `yolo` shell inherits the core's environment, `HOME`, credentials and agent sockets. `web_fetch`
  and `web_search` reach plain HTTP and cloud metadata addresses. Nothing reviews either. The mode's
  warning in the GUI says so.
- With a sandbox backend that has no network variant, an ordinary approval of a `network` call now
  fails after the review rather than before it. Both product backends have the variant.
- Nothing the model sees changes (tool descriptions, schemas, instructions), so prompt cache
  prefixes are unaffected. No persisted format changes.
- Windows has no sandbox backend yet; this decision does not add one.
