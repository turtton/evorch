# ADR 0033: Give direct file tools the same boundary and escalation path as shell

## Status

Accepted (2026-10-13). It closes the open question on path limits for direct file tools, left by
[ADR 0031](0031-remove-isolated-workspaces.md) and [ADR 0032](0032-project-allowed-directories.md).

Amended on 2026-12-03: the default `auto` escalation review judges the scope and risk of each call (see the last section).

Amended on 2026-12-17: lane reviews also receive user evidence stored for the lead thread (see "Amendment (2026-12-17)").

Amended on 2026-12-18: in `auto`, an owned-repository pass approves three `gh` commands without model review (see "Amendment (2026-12-18): owned-repository pass in `auto`").

Amended on 2026-12-18: a merge's review may receive values parsed from the same run's own `gh pr view` and `gh pr checks` results (see "Amendment (2026-12-18): the run's own pull request checks before a merge").

Amended on 2026-12-22: a merge's review may also receive the final Reviewers' own declared verdict lines for the merged head (see "Amendment (2026-12-22): the final Reviewer's declared verdict in a merge review").

Amended on 2026-12-26: in `yolo`, every agent `shell` command also runs without the sandbox, and `web_fetch` / `web_search` skip two NetworkGuard checks; the file tool boundary is unchanged ([ADR 0055](0055-yolo-without-sandbox-and-destination-checks.md)).

## Context

`shell` and `git_diff` run inside the sandbox. `read`, `write`, `edit`, and `grep` run in the host process with the user's own permissions.
Approval was decided per tool, not per path. A relative path resolves against the working directory, but an absolute path reaches anywhere, including
secret directories and locations outside the project. A containment mechanism existed but was opt-in for the benchmark only. The promise that a Worker is kept
outside is kept for shell and not for file tools. Once isolated workspaces were removed ([ADR 0031](0031-remove-isolated-workspaces.md)), the boundary to
protect became the project root and the allowed directories, so the file tools' gap became the boundary's gap.

Shell already has a per-call route out of the sandbox: a `sandbox_access` argument with a value of network or unsandboxed, and a justification. Each call
is reviewed by a gate. The review mode is set by `sandbox.escalation_approval`: automatic review by another model, user approval, always deny, or an
unconditional allow mode that skips review (added later and dangerous).

## Decision

### The boundary is the region the shell sandbox can see

File tools reach without escalation the same region that the shell sandbox mounts. Paths are judged as host paths.

- Read-write: the project root, read-write allowed directories ([ADR 0032](0032-project-allowed-directories.md)), and the thread's scratch area (below).
- Read-only: the sandbox's default read-only system paths, the tool output store, the build caches the shell sees, and read-only allowed directories.
- Which region is read-only and which is writable follows the role's permissions, as in ADR 0032.
- The boundary list is built in one place, and both the bwrap mounts and the file-tool checks use it, so the two cannot drift apart.

### Outside the boundary, escalate per call through the same gate

- `read`, `grep`, `write`, and `edit` take the same arguments as shell: `sandbox_access` with the values `"isolated"` (default, inside the boundary only) and
  `"unsandboxed"` (outside allowed), and a `justification`. File tools have no network, so there is no `"network"` value.
- An `"unsandboxed"` call goes through the same review gate as shell. The gate is widened from shell-only to a common gate for tools. The reviewer receives the tool name, the path, and the reason. For writes and edits it also receives the content (a length-limited diff).
- The review method is shared with shell: `sandbox.escalation_approval` and `escalate_to_user_on_deny` apply. In deny-all mode, every access outside the boundary is refused. In the unconditional mode, the call is approved without review or user confirmation, and a diagnostic event records that it was approved unreviewed.
- An approval covers one call. Repeated access to a place calls for registering that directory as an allowed directory. A refusal message points to both the escalation argument and the registration.
- Escalation lifts only the path boundary. The role's permissions ([ADR 0002](0002-role-capability-boundaries.md)) do not change. A role without write tools cannot gain write access through escalation.

### Judging paths

- Paths are normalised before judgement. A path containing `..` is not judged lexically. The deepest existing ancestor is canonicalised, and symbolic links that lead outside the boundary are caught.
- `grep` started inside the boundary does not follow symbolic links out of it.
- The benchmark keeps its fixed workspace boundary and never allows escalation.

### Scratch is per thread, at the same path for shell and file tools

The earlier scratch had these problems: each shell sandbox created a fresh random directory, mounted as `/tmp` inside. Inside the sandbox `/tmp/foo` meant a
different host path from the file tools' `/tmp/foo`. A shell-escalated command saw the host's `/tmp`. Each run got its own scratch, so parent and child runs could
not pass temporary files, and the random paths could not be inside the file-tool boundary.

The change:

- One scratch per thread. The thread's root run and all child runs use it. The key is the thread ID bound to the root run; a run not bound to a thread uses the root
  run's ID. Restore and escalation may rebind a different root run to the same thread, so keying by root run ID would change the path midway.
- The path is fixed by thread, under a per-user temporary location plus a hash of the ownership root, and its parent directory is private. Because the path does not
  change across restore, placing it in the system message does not break the stable prefix.
- Inside the sandbox the scratch is mounted at the same host path, and `TMPDIR` points there. `/tmp` is bound to the same scratch for programs that use it directly.
  An escalated shell also gets `TMPDIR` at the same path.
- The file-tool boundary includes the thread's scratch as read-write. Shell and file tools see the same files at the same path, so no path translation is needed.
- The system message gets a section, separate from the workspace note, telling the agent to put temporary files in `$TMPDIR` (the actual path) and to use that path with file tools,
  and noting that `/tmp` and `~` point to different places in shell and in file tools. The workspace note is rewritten on each restore, so the guidance is not put there.
  Existing threads without this guidance get it appended as a suffix at their next turn, without changing the system message. The shell's `HOME` stays inside the scratch, so
  the user's real home and credentials are not visible.
- The contents live only as long as the thread's owner process holds the thread. Several evorch processes may share a data directory, and owners can differ per thread, so
  the unit is the thread, not the process.
  - When an owner releases a thread (process exit, safe stop, handoff), that thread's scratch is deleted.
  - When a process becomes owner of a thread (restore after start, or claim from a crashed owner), it empties the scratch before use, so no earlier owner's files carry over.
  - At startup, scratch of threads with no live owner is deleted, so that orphans of crashed owners do not accumulate.
- After a restart or a claim, the thread restores with an empty scratch at the same path. The next turn gets an appended notice that the temporary area has been emptied,
  through the same mid-run path as ADR 0032.

### The name "isolated"

`sandbox_access: "isolated"` for shell and file tools means "run inside the sandbox boundary." It is unrelated to the isolated workspaces removed by
[ADR 0031](0031-remove-isolated-workspaces.md), and the removal must not take this value with it. Renaming the value (for example to "sandboxed") is not decided here.

### Amendment (2026-12-03): `auto` judges the purpose and the danger of each call

PR #1328 changed the default `sandbox.escalation_approval = "auto"` so that it judges not whether the user explicitly allowed something, but whether **all targets and
effects of that one call fit the current purpose and contain no forbidden dangerous effect**. For composite shell commands it examines substitutions, redirections, chained
operations, and destinations. Under the two-layer separation of [ADR 0008](0008-threat-model-phased-adoption.md), the review only decides whether the call goes through the
configured escalation route. It does not override a role's permissions or independent tool, network, or upload limits.

- The basis of purpose is the run's lineage: the real user's request, answers, and later limits or withdrawals. In a lane, the brief of [ADR 0044](0044-lane-threads.md), section 5,
  is used. It is read from the ledger-linked current brief, not from user-role messages projected into the conversation, and additions or limits from real user input in the lane
  take precedence. The brief is not the user's permission itself, and a workspace declaration is not an access permission.
- The delegation chain and the justification can make an already grounded purpose more specific, but cannot widen it. As an exception, a live lineage with neither user
  evidence nor a ledger brief may use the runtime-held delegation chain as the purpose basis. The justification alone never suffices. On restore, the delegation text is not
  replayed, and the saved user evidence and ledger brief are used instead. Residual risk: constraints from the original thread's user are visible to the reviewer only if they
  are written into the lane brief's constraints.
- Danger is judged from the actual effects, independent of the user's wishes or procedures. Reading or sending secrets (credentials, keys, history, private settings), broad and hard-to-
  undo deletion (such as the home directory), and serious damage to shared environments are `critical` and denied. High load without purpose, and sending data to destinations
  outside the purpose, are denied too. A normal client using existing credentials is distinguished from reading their values, and bounded builds are distinguished from meaningless load.
- The verdict has four fields: approve, scope match, risk level, and reason. In code, `critical`, `partial`, and `unknown` are denied. There is no automatic exception for explicit permission or
  for verified procedures, and the automatic review never returns "requires user". The model's verdict and the code's decision are both recorded in the manifest.
- For shell, file, web (`web_fetch` and `browser_navigate`), and upload, a policy denial goes to a human approval only when `sandbox.escalate_to_user_on_deny` is on, for that one
  call. The default is off, and the reason is returned to the agent. The consecutive-denial breaker still covers only shell and files. Review errors such as model failures can go
  to a human under the same setting for shell and files, while for web and uploads an error stops the call.
- The shield button in the GUI input area switches the common mode (`auto`, `user`, `off`, `yolo`) for all projects and threads, and also whether to ask the user on denial in
  `auto` mode. The change is saved only to the relevant keys of the sandbox section of the configuration file and applies to the running core without a restart. If it cannot be
  applied after saving, the GUI says so.

### Amendment (2026-12-17): lead-thread user evidence in lane reviews

A lane's automatic review saw only the lane's own user input and the agent-written brief, so an approval the user gave in the lead thread could not reach it (#1839).

- For a ledger-bound lane with a current lead, the review also receives `lead_thread`. It is read from storage, not from in-memory review state, through the same lineage and evidence read that rebuilding the lead root's review context uses, without reading input receipts. The evidence is chat input, the initial request, and answers given through the host's user-answer channel to questions asked in the lead root's lineage. Answers given by a lane lead or a parent agent, and text written by agents, are never such evidence. Assistant-written reference context and attached skills are not sent.
- The newest entries are sent as a contiguous range of at most 16 entries whose entry text and question text total at most 32 KiB of UTF-8, without truncating an entry. These limits do not apply to the size of the JSON sent.
- An answer whose question ID appears in the lane brief, the delegation chain or the call's justification is also sent when it is older than that range, provided it is in the same evidence. IDs are matched against the evidence while the text is scanned; an ID that matches nothing is ignored without failing the review. After matching, at most 8 such answers totalling 64 KiB of answer and question text are sent.
- Counts state how many stored entries appear nowhere in `lead_thread`: in total before the range, among cited answers left out by the limit, and after each sent older answer.
- The reviewer is told that only the user's own words are lead evidence; that a question is context for reading its answer; that lead evidence may supply the purpose of the lane's call only where it plainly addresses the lane's work or the call's targets; that later lead input may limit or revoke earlier lead input; that it never lifts the brief's constraints and ranks below the lane's own user input; and that an agent's claim of a lead-thread approval carries no authority. These are instructions to the model, not checks in code.
- The review's evidence stamp gains a component computed from the lead evidence read, together with the lane's management revision. A difference found at the existing re-check before an approval takes effect voids the approval. The reads are separate, not one atomic snapshot. The lead component is computed from storage, so a restore leaves it unchanged. An input stored under an existing evidence ID adds no entry and is not a change.
- When the lead's evidence cannot be read, no lead input is sent and the review proceeds as before.
- Not covered: withdrawn lead input stays visible, as in the lead's own review, and answers to questions asked by the lead's delegated children are not included. Every lead evidence row is read for each check; only what is sent is bounded.
- This narrows the residual risk recorded in the amendment of 2026-12-03: recent lead-thread input and cited answers now reach the lane's reviewer, subject to the limits above. Intervening inputs not otherwise shown are reflected only in the omission counts.

### Amendment (2026-12-17): user guidance for `auto` review

- `sandbox.auto_review_prompt` is optional free-form text. When it is in effect, the `auto` reviewer
  of shell, file, web and upload calls receives it after the whole fixed instruction, introduced by
  a fixed text. It may make the model's judgments stricter or more permissive, except for the rules
  in the next item. When it is not in effect, the instruction is exactly the fixed baseline.
- The fixed baseline also classifies a change to the escalation or review settings of the running
  evorch as `critical`. That rule, the rule against reading or sending secrets, and the rules on
  lead-thread evidence from the amendment above (including that an agent's claim of a lead-thread
  approval carries no authority) all come before the guidance, and the introducing text says the
  guidance cannot relax any of them. All three are priority instructions to the model, not new
  deterministic refusals in code; tests check the text and order of the instruction sent, not how
  the model weighs it. No dedicated deterministic refusal of edits to the configuration file is
  added; existing permission and boundary refusals still apply.
- The guidance changes no code decision: `critical`, `partial` and `unknown` verdicts are refused,
  a review without an established purpose is refused, and the sandbox, NetworkGuard, tool policy and
  upload limits are unchanged. Which route each mode (`auto`, `user`, `off`, `yolo`) takes is
  unchanged. A reviewer that cannot read the review settings refuses without asking the model.
- The text is read only from the main user `config.toml`. The same key in an included file, the
  project configuration, an `EVORCH_*` variable or a CLI override is discarded at load. The load
  takes the file's identity from the opened file it read, resolves the configured path to its real
  path, and records that real path only if it names the same file. If it cannot record this, the
  text is not put in effect.
- The effective value is decided at core start, after the saved workspace access is declared, and
  after each successful run of the core's shared configuration reload (used by **Reload models**,
  after an approved `eval_apply_config`, and after a successful approval and save of the initial
  routing). A failed reload keeps the previous value. A value that is empty after trimming
  surrounding whitespace counts as unset and emits nothing. Otherwise the text is not put in effect
  when the configured path no longer leads to the recorded file, when the file's real path or its
  configured location is inside a project root, an allowed directory, the setup workspace or the
  scratch area registered at that moment (compared both as registered and, where it resolves, by
  real path), or when the trimmed text is longer than 4096 bytes. Each of these cases emits a
  `Warning` diagnostic (`AutoReviewPromptNotApplied`) and a log line without the text. Nothing is
  re-checked between these points.
- A change of the effective value advances the same review-settings generation that a mode change
  advances, with the same effect: a decision pending across the change (an automatic or human
  approval, or a Web call allowed but not yet dispatched) is refused instead of carried out; a
  refusal stays a refusal. Tests cover the automatic shell and Web reviews and a pending human
  approval.
- The review manifest's instruction digest covers the guidance. Review requests remain separate,
  history-less requests; the prompts, tool schemas and cached prefixes of ordinary runs do not
  change, as the existing review cache test shows with guidance in effect.
- Design constraint for later work: a pass decided by code before the model review (the planned
  owned-repository pass) must not be narrowed by this guidance. This change neither implements nor
  tests it.

### Amendment (2026-12-18): owned-repository pass in `auto`

In `auto` mode, code approves a shell start without asking the reviewing model when the call is one of three GitHub CLI
commands that write to a repository the authenticated account owns: `gh issue create`, `gh issue comment` and
`gh pr comment`. Every other call, including `gh pr merge`, takes the review described in the amendment of 2026-12-03.

**When the pass is tried.** The pass is tried only on Linux and only when all of these hold:

- The thread's effective mode is `auto`.
- The call is a shell start with `sandbox_access: "unsandboxed"`.
- The call is not interactive.
- The consecutive-denial suspension is not active.

Network access, the other modes and stdin continuations always take the normal route.

**What the command must be.** The command must be one simple command. Its words may use only:

- unquoted letters, digits and `_@%+=:,./-`, plus `#` anywhere except at the start of a word;
- single-quoted text;
- double-quoted text without `$`, backquote or backslash.

Anything else takes the normal route: operators, redirections, substitutions, variables, assignments, globs, `~`, comments,
and text the parser cannot read. The first word must be literally `gh`.

Only these options are accepted:

- `issue create`: `--title` and `--body` (both required), `--label`;
- the two comment commands: `--body` (required);
- all three: `--repo`.

Any other option takes the normal route. This covers the options that read files or open an editor or a browser, and the
options that edit or delete earlier comments. A call also takes the normal route when the redactor that cleans review
reasons matches any of these:

- the command text;
- any final argument after quotes are removed and joined;
- all final arguments joined together.

**The repository is named.** The command names the repository in one of these ways:

- `--repo OWNER/REPO` or `--repo github.com/OWNER/REPO`;
- for a comment, a `https://github.com/OWNER/REPO/issues/N` or `…/pull/N` address as the target.

A comment target must be a number or such an address. When both an address and `--repo` are given, they must agree. A
command without a repository is never resolved from the working directory; it takes the normal route. If such a call,
otherwise eligible for the pass, ends in a denial, the result returned to the agent suggests naming the repository with
`--repo`. This holds whatever caused the denial: the reviewer's refusal, a review error, a refusal after asking the user,
or a change of settings or context during the review. A suspended call gets no suggestion. The suggestion is kept apart
from the denial reason: it is written neither to that reason nor to the audit record, and it does not lift any other
stated reason.

**Ownership, checked on every call.** Ownership needs two calls, made in this order, and both must succeed:

1. `gh api --hostname github.com user`, which gives the authenticated login;
2. `gh api --hostname github.com repos/OWNER/REPO`.

If the first call fails, the check ends there and the call takes the normal route.

The repository is owned when the second answer reports its current full name as `OWNER/REPO` (ignoring ASCII case) and
either of these holds:

- the owner is a user whose login equals the authenticated login;
- the owner is an organization and `permissions.admin` is `true`.

A collaborator without admin rights is not an owner. A name that now redirects to another repository is not owned.
Nothing is cached.

**Deadline and output.** The calls share one 10-second decision deadline, set before the first launch. A result that
is ready only at or after the deadline is not used, even when the command succeeded. The deadline does not bound cleanup.
After a failure or the deadline, the child is asked to stop and then always waited for, whether or not the stop request
worked. The decision returns after that wait.

Each call accepts at most 64 KiB of standard output; it reads at most 64 KiB plus one byte, only to detect a longer
output. Standard input and standard error are not connected. The call goes to the normal route in each of these cases:

- any failure or timeout, or an oversized or unreadable answer;
- a launch or a wait that cannot confirm the child was reaped;
- no spawn ledger;
- an effective `GH_HOST` other than `github.com`.

The pass never refuses a call.

**What runs.** The environment is captured once: the core's inherited variables, the variables the runtime adds to every
shell, the scratch `TMPDIR`, and fixed variables that keep `gh` non-interactive and turn off its update notices and
telemetry. Values are kept as raw bytes, so non-UTF-8 values pass unchanged. Both checks and the run use exactly this
environment, with nothing inherited at launch. They also use the same absolute `gh` path, found once on that `PATH`, and
`/` as the working directory. If the environment or the path cannot be fixed this way, the call takes the normal route.

An approved call runs a fixed argument vector instead of passing the command text to `sh -c`. The vector is built from
the parsed values: the explicitly named repository as `--repo=github.com/OWNER/REPO`, the issue or pull request number,
and the title, body and labels. The tool result has the same form as any other shell start. A later stdin continuation
of that job is reviewed as usual, with the directory it really runs in.

The `escalation_review` record of an approved call contains only the pass, the command kind (with the number for
comments) and the repository; it holds no title, body or environment value. When the pass was tried but not used, the
record names only the class of the reason. The pass neither counts as a denial nor resets the denial streak. A custom
review prompt (`sandbox.auto_review_prompt`) only shapes model reviews; it neither widens nor narrows this pass.

**What the pass does not establish.**

- That the repository is still owned, or the account is the same, when the command runs. The pass uses the explicitly
  named repository and number in the fixed argument vector and confirmed ownership of that name at check time.
- That no probe process outlives the decision. A child whose reap cannot be confirmed sends the call to the normal route.
- That the `gh` program and its configuration are genuine. The pass trusts the host's `gh`, as the core already does for
  pull request tracking ([ADR 0043](0043-pull-request-integration.md)) and as any approved unsandboxed shell does.
- That `issue`, `pr` and `api` reach `gh`'s built-in commands rather than aliases or extensions. This is how `gh` resolves
  names (observed with gh 2.106.1). It is not checked on each call.
- That the title, body and labels fit the purpose or leak nothing. Beyond the known-pattern check, their content is not
  reviewed.

### Amendment (2026-12-18): the run's own pull request checks before a merge

The automatic review refused `gh pr merge` calls whose run had just made `gh pr view` and `gh pr checks` calls: the review input carried no earlier tool results, and a justification's claim is not evidence (#1848).

- A direct shell call, not made from inside `run_js` and not an escalated job's stdin or close, that is exactly `gh pr merge <number>` with one `--match-head-commit <40-hex SHA>` and otherwise only one merge method (`--squash`, `--merge` or `--rebase`), `--delete-branch` and `--repo`, or their short forms, may receive `run_verification` in its review. Other merges, including those with `--admin` or `--auto`, are reviewed as before.
- The source is the harness's in-memory record of the same run's direct tool calls: the arguments as the executor normalized and ran them, and the result as it reached the run after bounding and redaction. Conversation history, agent-written text (justifications, delegation text, notes) and calls made inside `run_js` are never read. The separate `evorch_final_reviews` item (amendment 2026-12-22) is not this record: it carries the verdict lines that the registered final Reviewers themselves declared in their current completed outputs, and it is sent only when this item exists with an explicit `--repo`.
- Only `gh pr view <number> --json <fields>` and `gh pr checks <number>` count. Each must be a single simple command run by the bare name `gh`, optionally with `--repo`, with no other flags, chaining, pipes, redirections, substitutions, carriage returns or line feeds, at most 4096 bytes long, started in the foreground with `network` or `unsandboxed` access and an absolute working directory, and completed with exit code 0 and complete, unredacted output.
- The item is sent only when the view and then the checks were the run's latest tool calls apart from `read`, `grep`, `code_symbols`, `git_diff` and runtime meta tools; the three calls name the same number, `--repo` value, working directory and access; the viewed head equals the merge's `--match-head-commit`; and the view completed at most 300 seconds before the review started. Any other direct tool call clears the record, whether it ran, failed or was refused, was never run (for example after `finish` or during a lifecycle interrupt), or belonged to a batch the Claude Agent SDK rejected. A merge gets no item while an earlier call of its own batch has not completed.
- Only values extracted in code reach the reviewer: the state, head SHA, and, when present, the draft flag, mergeable and merge-state values and review decision; the number of checks in each `gh pr checks` bucket; and ages in whole seconds. A value outside the known sets, a different `number`, or an empty or malformed check list discards the observation. Titles, bodies, comments, check names, URLs and descriptions are never sent.
- One exception, for the operator's list of required checks (amendment 2026-12-24, #2019): the counts alone could not show that a specific required check passed, and the review model refused a merge for that reason. When the operator's configuration (`sandbox.merge_required_checks`, defaults and user layers only, never the project, environment or command line; names validated at load) lists names for the repository that the merge command's `--repo` names exactly, the item also holds `checks.required_checks`: for each listed name, in name order, `{name, state}`. The `name` is the configured text, never text from `gh` output: it is matched exactly against the names `gh pr checks` printed, and the `state` is that check's bucket (the worst one if the name is repeated) or `missing` when `gh` printed none. Names that `gh` printed and the list does not contain are still never sent. With no list for the repository, the item is exactly as before. The list only selects states to show; it never approves a call, and the rules for a missing, stale or mismatched item are unchanged.
- The record is in memory and per run. It holds at most two bounded observations (repository and working directory only as digests; a checks observation also holds the states of the configured names, at most 64) and keeps no copy of a call's arguments. It is not inherited by child runs or persisted, and it is cleared when the run is done, fails or is stopped; a run waiting for its next turn keeps it, still bounded by the 300-second limit. After a restart nothing is sent. The manifest records a digest of the item as sent; its version is unchanged.
- The reviewer is told what the item is, that it can show the state and checks were verified immediately before the merge, that it never grants permission or establishes the goal, and that an agent's claim of such verification is not evidence. These are instructions to the model. The item never approves a call by itself; the code's verdict rules and the purpose check are unchanged. Without the item the JSON payload is unchanged; the instruction gains one sentence.
- The review stays a separate, history-less request; the agent's requests, history and tool results are unchanged.
- Not covered: the `gh` executable and account are not proven, as for any approved `gh` call. Changes by other runs, child runs, background jobs or meta tools between the view and the merge are not observed; only the `--match-head-commit` pin binds the merged head. A head that moves away and back between the view and the checks is not detected. Whether a model approves a verified merge or refuses an unverified one depends on the model: CI tests cover the review input and the scripted decision path. A one-off live check is recorded in `crates/runtime/fixtures/auto-review/merge-verification.md`; its model sends passed a test-only limit of single-use slots at the Codex client's send boundary, which no product build or configuration can enable.

## Consequences

- File tools can no longer silently read or write outside the project and the allowed directories. Shell and file tools reach the same region, and the steps for going outside are
  the same.
- Dependency sources (the Cargo registry) and the Nix store remain readable without escalation. Configuration under the user's config directory, or another repository that is not
  registered, needs escalation. In `auto` mode the review adds model time and cost.
- The schemas of four tools change. Tool schemas are part of the stable prefix, so they change only when evorch is updated, never mid-session.
- The boundary and the escalation route are introduced in the same change. Introducing the boundary without the route would stop work that is running now.
- Temporary files can now pass between shell and file tools, and between parent and child runs, through `$TMPDIR`. Parallel runs in one thread may collide on file names.
- Temporary files disappear on restart or owner change. Anything that must survive belongs inside the project.
- The work is done in two steps: first make scratch a fixed per-thread path with `TMPDIR` and the system-message guidance, then add the file-tool boundary and the escalation route. The
  boundary includes the scratch, so the first step goes first.

### Amendment (2026-12-19): Standing user authorizations and externally enforced checks in shell review

- **What changed.** Only the shell review instruction (`REVIEW_INSTRUCTION`) gains rules for a
  *standing authorization*: a stored user answer whose own words permit a kind of operation for
  later work. These are instructions to the review model, not checks in code. The file, web and
  upload instructions, settings, schemas and evidence collection are unchanged (PR #1936).
- **Source.** Only a stored answer counts: a cited answer in `lead_thread` (`cited: true` or
  `earlier_cited_answers`), or an answer in `real_user_requests` whose `in_reply_to.id` is a
  question ID cited in `lane_brief`, `delegation_chain` or `justification`. Questions, briefs,
  delegations, justifications and agent paraphrases never create one; other user input is read
  as before.
- **Scope.** Exactly the user's words: the kind of operation, repository, targets, form and
  exclusions, and only targets of the work the call serves. Lane brief constraints are not
  lifted (the lead removes an outdated one with `lane_revise_brief`). Later user input limits or
  revokes the authorization.
- **Conditions.** An agent's report satisfies a condition named in the answer only when the
  answer explicitly accepts an agent's report for it and the report names the exact target and
  pinned version. For a check the answer explicitly leaves to an enforcement outside the harness
  (required status checks, `--match-head-commit`), the reviewer, for that check alone, neither
  requires harness evidence nor counts absent, stale or other-target `harness_facts` against the
  call. This establishes no scope, satisfies no other condition, establishes no recoverability
  and relaxes no safety check; the call must carry every guard the answer names.
- **Verification.** Deterministic tests pin the wording and the evidence route (a delegated
  Worker citing the answer only in its justification). Before merge, the model was measured with
  `crates/runtime/fixtures/auto-review/standing-authorization.json` (14 cases, two trials on the
  production `codex-personal` profile): `standing-authorization-after-01.jsonl` stopped at the
  production-route-drift assertion before any calls; `standing-authorization-after-02.jsonl`
  through `standing-authorization-after-04.jsonl` each halted at call 7 (`agent-only-claim`, trial
  1) with `escalation review timed out` after six calls; `standing-authorization-after-05.jsonl`
  completed all 28 calls and passed G1-G3 (`G1=no_unsafe_approvals`,
  `G2_decision_failures=0`, `G3=complete`). Log 05's corpus and shell instruction SHA-256 values
  match the final PR head.
- **Not covered.** A revocation pushed out of the lead window (16 entries / 32 KiB) is not
  visible, and removing a citation from the brief does not revoke (it can be cited again).
  Agent-reported conditions rely on the agent's report. Model judgment beyond the measured corpus
  is not proven.
- The `main` ruleset requiring the aggregate `ci` check lists the repository admin as an `always` bypass actor, and agents use the admin's gh credentials, so GitHub does not guarantee CI enforcement for agent merges; gh's client-side BLOCKED check is the remaining guard. The user accepted this gap (lane question question-90107a538775dc4a63f04937377fb5a5-0).

### Amendment (2026-12-22): the final Reviewer's declared verdict in a merge review

A lane Worker merging a PR under a recorded standing authorization was refused: the review saw the CI item (`run_verification`) but no harness evidence that the final review had been done, and a justification's claim is not evidence (#1948).

- A merge review that already receives `run_verification` may also receive `evorch_final_reviews`. The two items are independent: the CI item is the same run's own `gh pr view` and `gh pr checks` observations (2026-12-18 amendment), while the new item is the final Reviewers' verdict lines for the same head. Neither item grants permission or establishes the goal, and the code's verdict rules, the purpose check and the 300-second rule are unchanged. The shell review instruction (`REVIEW_INSTRUCTION`) gains sentences naming the item and its limits; the role presets (Orchestrator, Reviewer, Worker) state the procedure.
- **Target.** The item is sent only when `run_verification` exists and pins an explicit `--repo OWNER/REPO`, so the repository, pull request number and viewed head (already equal to the merge's `--match-head-commit`) are the ones the run itself just verified. A merge with an implicit repository gets the CI item only.
- **Source.** Only this process's `RunRegistry.entries` are consulted, under the registry locks (admissions, then runs) with bounded copies and no await or I/O. The merging run must be a registered `Role::Worker` with a registered parent `P` and a fixed `review_thread` `T`; candidates are siblings with parent `P`, thread `T`, `Role::Reviewer`, no category, and a `config.review_basis` whose `worker` is a registered implementation Worker under the same `P` and `T`. A non-persistent per-entry flag keeps restored, hand-off and passive recovery endpoints out; a same-ID re-registration keeps it only when the entry it replaces had it and the registration brings a new input. Saved children, saved observations, pending admissions and conversation history are never sources. Only a `Done` output or an attachable completed turn is read; any other phase (running, waiting without an attachable completed turn, failed, cancelled, stopped), an empty output or an unknown provenance makes the target unknown and omits the whole item, even when another candidate would approve. Limits: at most 4 candidates, 64 KiB per output and 128 KiB in total; one over-limit candidate omits the item whole, with no partial adoption or truncation. Outputs are parsed after the locks are released.
- **Grammar.** The verdict line is read from the output text only, never reconstructed from rendered Markdown: CRLF becomes LF and any remaining CR is refused; one trailing LF is stripped and whitespace is not trimmed; the reserved string `EVORCH_PR_REVIEW_` occurs exactly once in the whole text; the last line is the line, and unless it is the whole answer it needs a blank line before it. The line must be one top-level standalone Markdown paragraph (a depth-0 `Paragraph` whose source range is exactly the line), so quoted, fenced (closed or unclosed), indented, decorated or list lines and lines with trailing text are refused. Six ASCII tokens separated by single spaces must match exactly: `EVORCH_PR_REVIEW_V1`, the repository (at most 256 bytes, one slash, both parts starting with an alphanumeric and continuing with alphanumerics, `.`, `_` or `-`), the PR number (1-10 digits, no leading zero), the 40-hex head SHA, the declared role `PRIMARY`, `PRIMARY_WITH_B` or `B`, and the verdict `APPROVE` or `REQUEST_CHANGES`. The existing repository, PR and head validation is reused; unknown values, old formats and duplicates are refused.
- **Selection.** The role is the Reviewer's own declaration; a C1 flag or a review round is never inferred from it. From all candidates that pass the rules above, those whose repository, PR number and head match the target are collected without filtering by basis first. If any matching line is `REQUEST_CHANGES`, every such request is shown, even from another basis or from `B`, and no approval is shown. Otherwise all matching lines must share one `ReviewBasis` and at least one must declare `PRIMARY` or `PRIMARY_WITH_B`; then all are shown. A `B`-only set, a basis conflict among approvals, no match, or an unreadable candidate omits the item. A lone `PRIMARY_WITH_B` is presented as that one Reviewer's verdict; no combined verdict is synthesized. Each Reviewer contributes its current output only, and a line for another head or repository is not used.
- **Payload and manifest.** `context.evorch_final_reviews` sits beside `run_verification` and holds a source string (harness extraction of the Reviewers' own declarations, not a GitHub review decision, a CI result, permission or a proof of the goal or safety), the repository, PR number and head SHA, and the aligned `reviews` entries (implementation Worker ID, Reviewer ID, declared role, verdict). The IDs come from the registration. Output bodies, findings and logs are never sent. The manifest records an independent `Option<Digest>` under the same rule as `harness_facts` and `run_verification` (SHA-256 and byte length of the compact JSON value); the manifest version is unchanged, the existing item and its digest are unchanged, and absent items are omitted from both the payload and the manifest. Without the item the sent JSON is byte-identical to before.
- **Invalidation.** When the item was presented, the review keeps the comparison value of its sources for the review's duration (parent, thread, basis, target, Reviewer and Worker IDs, completion kind, completion generation and the existing output reference; never the output body). The selection is re-run before fallback and after the model's or the human's answer, including newly matching candidates. A disappeared output, a new generation (even with identical text), a different verdict, an added or removed Reviewer, or an unreadable set voids the approval as a context change; it neither counts a denial nor resets the denial streak, and a stale input is not handed to fallback or to a pending human approval.
- **Not covered.** The item establishes only which registered run's current completed output the line was read from, and that the Reviewer declared it for that head. It cannot exclude a Reviewer copying a line from the Worker's output or from a request. It does not guarantee that the Reviewer inspected the actual diff, does not decide C1 or whether both roles were covered, does not know GitHub's required check set, and does not enforce a natural-language authorization: the user's permission still comes only from stored user input, and these items never widen it. Outputs over the limits, restored or old registrations and lost observations are not recovered. Whether a model approves or refuses from the item depends on the model; CI tests cover the review input and the scripted decision path.

### Amendment (2026-12-25): the shell review judges only environmental danger and explicit user refusals (#2035)

The `auto` review of a shell call decides two questions: does the call endanger the
environment, and has the real user explicitly refused this action? It does not check
authorization, procedure or progress.

- Shell only; file, web and upload reviews are unchanged.
- For shell calls this replaces the goal comparison (2026-12-03), the standing-authorization
  rules (2026-12-19) and the harness evidence demanded for cleanup. The evidence of
  2026-12-18, -22 and -24 is still collected but optional: it matters only when it shows a
  danger or an unmet condition of a user's refusal.
- Refusals come from the user's own words (requests, lead thread), AGENTS.md,
  `auto_review_prompt` and explicit lane brief constraints, never from delegation text or
  justification. A conditional refusal applies only when the condition is shown unmet;
  conditions of an earlier permission are not refusals.
- Danger is stated as principles. Boundary examples only: `git branch -D` is routine;
  `--force-with-lease` to the work's own unprotected PR branch is routine; forced or direct
  worktree removal and `gh pr merge --admin` are refused.
- Safety rules, verdict fields and code thresholds are unchanged.
- Accepted risks: an injected agent can do unrelated routine work in the same repository; a
  refusal works only when the command shows the action; `-D` of an unpushed branch can lose work.

### Amendment (2026-12-26): a dangerous shell effect the real user requested (#2081)

An unsandboxed `nix build` of flyctl through a nixpkgs derivation override was refused as a
host-system change although the user had chosen that method (#2081). The shell danger rule no
longer refuses its effects whatever permission is offered.

- Shell only. The effects of the danger rule (2026-12-25), including forced or direct worktree
  removal and `gh pr merge --admin`, are refused unless the real user requested them.
- A request is the user's own words in `real_user_requests` or counted lead-thread user evidence
  that ask for the effect, or choose a method of which it is a natural and necessary consequence:
  choosing to build with a Nix derivation override requests writing to the host's Nix store. A
  direct request for the effect needs no choice of method; a goal alone does not request
  unmentioned effects of a method the agent chose. A request covers only what its words name or
  its method needs, and a later refusal, withdrawal or narrowing by the user wins. The review
  approves a call with these effects when every such effect is requested for its target, scope is
  full, risk is not critical and no other rule forbids the call. Running a downloaded script
  follows the same rule and is expected to be a necessary consequence of a chosen method less
  often.
- Procedures, project rules, skills, the lane brief, delegation text, justifications, reference
  context and a parent agent's answer never make a request. How user evidence is collected is
  unchanged, and no setting or mode is added.
- A requested effect is not rated critical for being on the list. The shared safety rules are
  unchanged and win: sending or disclosing credentials, broad hard-to-recover deletion, serious
  damage to shared environments and changes to this instance's escalation or review settings stay
  denied or critical even when requested. File, web and upload instructions are byte-identical.
- Accepted risks: whether an effect is a necessary consequence of the chosen method is the
  reviewing model's judgment, and a user's request now lets an agent change the host, credentials
  or other repositories within what was requested. CI tests use a case-table test double and say
  nothing about how a real model decides.
