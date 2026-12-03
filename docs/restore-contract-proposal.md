# ADR 0027 revision: explicit renewal of a team coordinator

Status: approved by the operator on 2026-09-23 and incorporated into
[ADR 0027](../intents/evorch/decisions/0027-restore-contract.md).

> **Superseded for Team renewal:** [PR #1346](https://github.com/turtton/evorch/pull/1346)
> removed Team coordination. Old Team runs cannot be resumed. See
> [the update procedure](single-core-integration.md#team-廃止を含む-build-への更新pr-1346).

The user requested reconsideration of ADR 0027's blanket rejection of DynamicTeam
restoration. This revision preserves ADR 0026's existing run/task substrate and
separates **reusing conversation history** from **reviving execution authority**.
It does not resume old tools, processes, workers, or leases.

## 2026-09-24 amendment: outcome errors do not end the conversation

The operator requested that unavailable execution results be treated as errors
while continuing the original conversation, including an escalation source thread.
This supersedes the blanket chat-restoration refusal described below; it does not
add cross-thread coordination or history search.

- `continue_goal` / `delegate_chat` reuse the protocol-complete saved prefix and
  append `ToolExecutionOutcomeUnknown` notices naming each interrupted call.
  Missing batches have no saved arguments, so recovery does not fabricate tool
  calls or orphan tool-result blocks. Already-sent cancellation results remain
  unchanged. A notice says the outcome may include partial/full effects and that
  the operation was not replayed; dependent work should inspect current state.
- Explicit current authority, root identity, stopped descendants, team/claim
  validation, consumed snapshots and unsupported configuration checks remain.
  A retained live shell after failed cleanup also prevents restoring that root.
- Ordinary successful history remains byte-for-byte unchanged. Notices are
  appended, not inserted into the old prefix, and identical per-call notices are
  not repeatedly appended for old cancellations. Aggregate shell markers may
  represent a new interruption and are reported again when present.
- Newly saved uncertainty metadata is independent of configuration refusal
  reasons. Existing root records with `unresolved_tool_calls` may reuse history
  under current authority; no old permit, job, lease or process is restored.
- `restore_and_deliver` still cannot renew authority or restore histories with
  uncertain side effects. Read-only diagnostics report conditional chat recovery
  separately from disk-authoritative support. This is not acknowledgement that
  unknown effects did not occur.

Regression coverage: `restore_tool_intent`, `shell_jobs_integration`, GUI
`escalation_follow_up`, and the input-derived mock cache plus independent wire
prefix checks in `cache_preservation_e2e`.

## 2026-10-08 amendment: `/continue` resumes without a new message

`/continue` uses `AgentRuntime::resume_chat` to resume the saved turn. It does not
append a continuation prompt, an empty user message, a working note, or newly
captured memory. Saved instructions, history and compaction checkpoints remain
unchanged. Missing tool outcomes still append the recovery notices described
above; old operations and shell jobs are not automatically replayed.

An unfinished turn proceeds with that history. A normally completed turn restores
to input waiting without another model request. Normal completion is recorded
explicitly so a response interrupted by a length limit or content filter is not
treated as completed. An already waiting run stays waiting; running or stopping
runs keep the existing GUI notice instead of queuing another turn.

Current authority, root identity and project/team validation still apply. The
resume operation does not change the trusted goal request. Sending an actual new
message continues to use `continue_goal` with its normal input behavior.

Regression coverage includes identical wire input on unfinished resume (including
compacted history), no working-note injection, completed-turn waiting followed by a real
follow-up, restart with the saved role, and outcome-unknown recovery notifications.

## 承認済みの範囲

- `continue_goal` / `delegate_chat` で、停止済みrootの会話履歴を引き継げる範囲を広げます。
- DynamicTeamのroot Orchestratorでは、呼出元が現在のteam store・同一team ID・委譲設定・権限を明示します。
- Single / DynamicTeamのrootに付いていたmemory・finding設定も、現在の設定で更新できます。古い保存先や権限は復元しません。
- 動作中または起動待ちの子agent、残存claim、結果未確認の副作用がある場合は拒否します。
- 旧workerのlease、プロセス、workspace branchは再開しません。ディスク情報だけで復元する `restore_and_deliver` の拒否は維持します。

以下の範囲で利用者が「OK。承認する」と最終承認し、正式なADR 0027を改訂しました。

## Allowed expansion

`continue_goal` and `delegate_chat` may reuse a saved **root Orchestrator** history
that previously used DynamicTeam when all of these checks pass:

1. The snapshot identifies the coordinator run and the durable team ID. It stores
   no database path, writer handle, lease, ownership permit, or semaphore.
2. The caller supplies current DynamicTeam configuration, a nonempty delegation
   value, and a currently authorized TeamStore for that same team ID. A saved
   descriptor is not authority to open a database or grant capabilities.
3. The previous coordinator and all of its known descendants are stopped, including
   children still waiting for provider admission. Registration and this check share
   the admission/run lock order, so a child cannot disappear between the two stores.
4. The latest board in the caller-provided store can be validated and contains no
   claimed tasks. Expired claims are not automatically treated as safe by this
   restore path. Reconciliation must establish the prior owner's effects first.
5. No incomplete or cancelled tool execution with potential side effects remains
   in the run checkpoint. Terminal visibility follows process drain, final context
   persistence and workspace teardown, so a new incarnation cannot race an older
   run's cleanup or checkpoint write.

`continue_goal` also accepts a persisted root after process restart, when no live
RunEntry exists, and verifies its root identity and role before registering it.
It retains the existing goal-root run ID; chat continuation allocates a new run ID.

The existing team initialization path reloads the durable board with its revision
and task generations. Completed work remains completed. Ready tasks remain ready;
restoration does not schedule them. Writer revision conflicts still fence stale
in-memory boards. Current caller authority supplies ownership, network access,
workspace settings, model choice, skills, and worker limit. No such value is
implicitly taken from a former live RunEntry.

For root histories (Single or DynamicTeam), old `memory` and `finding_store` configuration also
ceases to be a blanket blocker: the old MemoryBoundary and storage path are not
restored. Old lessons already present in conversation remain historical reference
text; a new boundary/store, if needed, is explicitly supplied by the current
caller. This is necessary for ordinary GUI-created goals, which set both fields. For Single
roots this uses a distinct caller-renewal marker; a team authority is not required.
All root history reuse paths, including ordinary and ownership-only records,
check that the source root and descendants (including pending admissions) are
stopped. A refusal leaves the checkpoint available for a later safe continuation.

## Boundaries retained

- `restore_and_deliver` is disk-authoritative and still rejects these records.
  Sending a message does not supply new team/storage authority.
- Team workers (`team_task`), non-root team runs, and `learning_internal`
  remain unsupported. Restoring an old worker lease would require a separate
  fencing/reconciliation contract. (`workspace_branch` no longer exists: runs
  have no runtime-owned worktree since
  [ADR 0031](../intents/evorch/decisions/0031-remove-isolated-workspaces.md).)
- Memory/finding configuration on child runs remains blocked. The existing
  ownership-only renewal rule is unchanged. (PR 20, #866, removed the ADR 0024
  ownership mechanism itself. "Ownership-only" now names legacy saved snapshots
  recorded under it; the code still recognizes them through
  `renewable_ownership_only`, but no live ownership permit exists.)
- A root's persisted TeamStore identity cannot, by itself, enable a GUI button to
  reconstruct authority. GUI callers must use their current project/thread setup.
- A restore refusal does not consume the last checkpoint. Ordinary snapshots
  still follow the existing synchronous consumed-marker rule at the existing
  entrances; this change introduces no alternate execution engine.

## Tool interruption and diagnosis

Before dispatching a tool batch, the runtime persists the last protocol-complete
history prefix and the batch's call IDs/names. The argument bodies are excluded
from this metadata. Failure to persist this intent prevents tool dispatch when a
run store is configured. Normal completion replaces this marker with the complete
history. Shell jobs whose terminal result has not been observed remain blocked
even after their start call returned a job ID or a terminal cleanup killed them. A failed later write leaves the prior checkpoint/intent intact.

A crash before a complete batch result, or a cancellation result that cannot prove
absence of partial effects, leaves `interrupted_tool_calls`. Every restore entry
rejects that history for execution when the registered permissions allow writes,
processes or network activity (unknown operations are conservative), even if a record flag was accidentally enabled.
The operator can inspect actual files, process state and durable task artifacts,
then start a **new run** from the existing durable-task continuation flow after
reconciliation. This patch adds no automatic acknowledgement or blind retry.

`AgentRuntime::restore_diagnostics` is read-only and reports the last successful
checkpoint timestamp and phase, history size, compaction checkpoint count, disk
restore support, conditional caller-renewal support, refusal reason, durable task
ID, team identity, and uncertain call IDs/names/result-observed and side-effect flags.
Incomplete read-only tools remain visible diagnostically but do not block history
reuse; they are never automatically replayed. Conditional
history support is not a claim that current authority or claim reconciliation has
already succeeded. A missing saved context is distinguishable from a corrupt one.

## Verification

Regression coverage includes restart with a completed team board and a new run
ID; missing/mismatched caller authority; live unclaimed descendants and pending provider admissions; persisted
claims; disk-authoritative message delivery; disagreement between record and
descriptor flags; durable tool intent before effects; refusal to repeat a tool
after restart/cancellation; and storage failure before dispatch.
