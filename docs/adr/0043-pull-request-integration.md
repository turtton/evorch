# ADR 0043: The harness fetches the state of a PR linked to a thread, and uses it for display, notices, and review

## Status

Accepted (2026-10-28). The direction in "Decision" was agreed with the user, including the GUI option A.

Phase 1 (linking, fetching, GUI display, and supplying facts to review) and Phase 2 (CI-failure notices) have been implemented. The later revision in section 6b is recorded below. The implementation history is not kept here.

## Context

For a thread that uses a PR, the CI results, head SHA, merge state, and review comments live outside the harness. Unless the agent runs `gh` itself, it does not know them. Neither the harness nor the user can see the PR's state in one place.

- When CI fails, the agent does not notice until someone tells it.
- The automatic review of escalations (ADR 0033) cannot see PR, CI, or git state. Classifying automatic-review refusals showed that about 10% were refusals because the state could not be seen. In 33 cases, approval itself was accepted but refused as "state cannot be confirmed". For example, cleanup after `gh pr merge` depends on "the PR is merged and the head matches", which the reviewer could not check. (These counts were provided by the user's classification, and are not re-derived here.)
- Some threads do not use PRs. Bringing PR-related instructions or fetching into every thread would add load and wrong review input.

Existing parts used:
- Internal notices: `AgentRuntime::deliver_notice` (used by ADR 0036's completion notice). It reaches running or waiting runs without user authority.
- Delivery to finished runs: held messages, held until the receiver is registered again, with wakes limited per conversation. A run the operator stopped is not woken.
- Review input: `ReviewContext` and `EvidenceStamp`. `ReviewContext` holds the real user's request, the delegation path, and approved project rules.
- External input handling: SecretGuard, and an enclosure that marks untrusted text as data, not instructions.
- Cache contract (ADR 0003 and AGENTS.md): on normal turns, the sent system, tools, and input prefix do not change.

## Decision

### Purpose and non-purpose

Only for a thread that has a PR linked does the harness fetch and track the PR's state (CI checks, head SHA, merge state, review decision). It uses that state for three things:

1. display in the GUI;
2. notifying the agent of CI failures so that it fixes them;
3. passing the same facts to escalation review as "facts fetched by the harness".

**A thread without a PR gets nothing.** With no link, there is no fetching, no notice, and no review input item, and the review instructions do not assume a PR. The `run_verification` item of a merge review ([ADR 0033](0033-file-tool-path-boundary.md), amendment 2026-12-18) and the `evorch_final_reviews` item beside it (amendment 2026-12-22) are a separate path that this rule does not cover.

### Fetching goes through the gh CLI

- The harness runs `gh pr view --json …`, `gh api`, and `gh run view --log-failed` outside the sandbox. evorch holds no token.
- Fetching is behind a source trait, so tests use a fake.
- Only GitHub.com is supported for now. GitHub Enterprise is not. A provider column is the only concession to other hosts (for example GitLab). No wider abstraction is built now.

### Linking

- The source of truth is the user's explicit link in the GUI. New links and relinks are made from the thread's context menu ("Link PR…") and from candidate chips.
- A PR detected from tool output (for example after `gh pr create`) is **offered as a candidate from Phase 1**. The user confirms it with one click. It is never confirmed automatically.
- **No agent-facing link tool.** Adding a tool spec mid-run breaks the cache contract, and an agent's claim about a PR needs verification anyway.
- At link time, the harness checks the PR's repository against the local remote, and the PR's head branch against the worktree's branch. A mismatch is shown as a warning, and the link is still made (not refused).
- A thread has one active link at a time (this rule is revised in 6b). Relinking supersedes the previous link.
- **Unlink** ends an active link. Tracking stops, the badge and PR bar disappear, and no `harness_facts` are produced for review. Links of derived child threads are not affected.
- Stored in a new table. Compatibility with old data is not kept (AGENTS.md compatibility policy).

### Inheritance of links

- **Only open PRs are inherited. Merged and closed PRs are not.** When merge state cannot be confirmed, inheritance is held.
- Derived threads (escalation, fork, rewind) inherit the link. Lanes, a new kind of derivation, do not.
- Derived threads created after a merge are not offered candidates.

### Facts and untrusted text are kept apart

- **Harness facts** are structured API fields: state, head SHA, check status and conclusion, and fetch time.
- **Untrusted text** is CI logs, review comments, and the PR description. **The reviewer never receives it.** An excerpt of a CI log is given to the agent only, bounded, with SecretGuard applied, and wrapped in an enclosure that marks it as data, not instructions. The PR description is not delivered to the agent at all (see the display-only exception below).
- Check names, which third parties can choose, are length-limited and stripped of line breaks before they go into facts.

### Polling

- Targets are only threads that have a link, are not archived, and whose PR is not terminal (merged or closed).
- While checks are pending, poll at a short interval (for example 30 seconds). When stable, poll at a long interval (for example 5 minutes). Stop at merged or closed. On failure, use exponential backoff and a diagnostic.
- Also fetch on: a GUI refresh, an on-demand fetch at review time, and right after an agent's push or a `gh pr` command finishes.
- Triggers and notifications drive the loop, not fixed sleeps (ADR 0042).

### CI failure notices (auto fix per PR)

#### Targets and settings

- Each PR has a GUI **auto fix toggle**, default off. This follows the behaviour of Claude Desktop's auto fix as the user described it.
- A global switch `[pull_requests] auto_fix_enabled` (default true) stops automatic notices only. Manual notices still work. Only a trusted layer can change it.
- Settings and limits are shared across the PR.
- Notices go to the thread where auto fix was turned on. Changing that thread requires the user's confirmation. Inheritance does not change it. Unlink, archive, or deletion stops it.
- **On:** when CI fails, the harness notifies the agent automatically. The notice is only for a head that matches a push the agent made (see push attribution).
- **Off:** only the GUI shows the failure. The user can notify the agent manually with a "send to agent" action. While auto is off, detecting a failure does not produce an automatic card. A manual notice is added to the conversation as a real message, shown as a harness card. Turning auto off does not remove old cards.
- Only CI failures trigger notices. Review comments do not.
- While other checks are pending, auto waits. Manual notices go out at once. So the GUI may show "Failing" for a while before auto fix starts. This gap is intended.

#### Limits and stops

- One notice per (repository, PR, head SHA) across manual and automatic together.
- Up to 3 notices per PR, with a 10-minute cooldown. The count includes reservations and is taken at adoption.
- When the limit is reached, auto fix turns itself off. It is re-enabled only by an explicit reset. The SHA history is kept.
- The wake guard is the one in ADR 0044: 20 wakes without progress per source. The held-message `AUTO_WAKE_LIMIT` is not used. The source key is per PR.
  - The guard resets only on real user input or an explicit Resume. A head update, an ACK, or a poll does not reset it.
- A run the operator stopped is not woken automatically. The stop is durable. A manual send after a stop needs an explicit Resume.

#### Push attribution

- An automatic notice is only for a head that can be matched to an agent push. A head counts as the agent's when both hold:
  1. Since the last adopted head, the same thread has observed a successful completion of publishing (a synchronous shell with exit code 0 is the preferred signal).
  2. The `local_head` recorded at adoption matches the new PR head.
- **Relaxation at link time:** if a successful publish was already observed in the same thread when the link is made, and the local HEAD matches the PR head, that head counts as the agent's. This avoids missing the first CI failure after a push made just before linking (for example, a flow that creates a PR and then links it from a candidate).
- Any other head is **unknown**, and is not auto-notified. Manual notices and GUI display still work for an unknown head.
- After a restart, a head not yet reserved is treated as unknown.
- This is a conservative inference, not proof of who acted.

#### Delivery

- Notices go to Running, Waiting, and Done runs alike. They use a generalised version of ADR 0044's durable lane outbox for harness notices. Two alternatives were rejected: extending held-message wakes, and reusing `deliver_notice` for PRs.
- The source kind (Lane or PullRequestChecksFailed) is distinguished. A PR is never treated as a fake lane.
- A claim covers only one kind of source.
- Each notice has a stable ID.
- At the flush boundary, the snapshot, the receipt, the PR counters, and the guard are adopted in one transaction.
- A Done run is restored by the host before it is woken. If restoration fails, a typed NACK is returned.
- The receipt's provenance is HarnessNotice, and it is never recorded as real user evidence. The notice body must not become `real_user_requests`.
- Notice format: `[harness-notice kind=pr_checks_failed pr=#… head=…]`, followed by the facts and the enclosed untrusted CI excerpt. The notice grants no permission.
- Cache contract: a notice only appends at the end of the conversation.

#### CI logs and display-only text

- Up to 3 runs of CI logs are fetched. Raw output is capped at 1 MiB, the excerpt at 8 KiB and 200 lines, and the whole notice at 16 KiB. Fetching is cut off after 20 seconds.
- SecretGuard runs before truncation.
- Content inside the data enclosure is escaped.
- A provider ID is not used directly. Only one that has been matched to the run and head is used.
- **The PR title** goes into a GUI-only display type. It is not part of facts or review. SecretGuard applies, it is made single-line, and it is length-limited.
- **The PR description** is also a display-only exception, in a GUI-only display type. It meets all of these:
  - **Data path:** the only addition to `gh pr view --json` for the description is `body`. It is not added to facts, review payloads or manifests, notices, outbox, conversation, or model input. It reaches the GUI through the existing thread read reply, and editing only the body uses the existing display-change signal. No new event or query.
  - **Storage conditions:** SecretGuard runs on the full text before truncation. The body is cut to 16 KiB UTF-8 (the wire limit). Control characters (except tab and newline) and invisible formatting characters are removed, and newlines are normalised. If characters were removed and a secret is found before or after removal, the body alone is discarded. Paragraphs, indentation, and Markdown are kept as they are (no summary, extraction, or rewording).
  - **Rendering conditions:** rendering is passive. Images in any form (reference style, wrapped in links, inside tables, quotes, or lists, with any destination, including `http(s)`, relative, `file:`, `data:`, and `evorch-preview://`) and raw HTML are removed from the parser events before drawing, and are neither loaded nor drawn. Links open only when clicked, and only for absolute `http(s)` destinations. Other destinations are inert text. Conversation file resolution, preview, and link menus are not used.
  - **No supply to agent or review:** the body never enters the agent's context.
- **The diff totals** (amendment 2026-12-28, user decision `question-3a8f9201a0ee55b3734028b0ea1d8205-0`) are a third display-only exception:
  - **Data path:** the only additions to `gh pr view --json` for this exception are `changedFiles`, `additions`, and `deletions`. They are not added to facts, review payloads or manifests, notices, the outbox, conversation, or model input. They reach the GUI through the thread read reply and the lane ref card (unit D). Changes, including repair of an unreadable value, use the existing display-change signal. No new event, query, or fetch.
  - **Storage conditions:** the three values are stored as three nullable integers and adopted with the facts from the same fetch. All three are used together or none are: a missing or invalid fetched value hides only the totals. A stored value that cannot be read hides only the totals; the card or chip says "Diff totals could not be read", and the link's details are marked unreadable. A failed fetch keeps the last values, and merged or closed PRs keep their last fetched values.
  - **Rendering conditions:** the GUI shows only "N files +A −D", with totals only and no per-file list.
- No unnecessary warning labels in the UI (for example "external data — do not trust" or "not a user message"). Untrusted-text distinctions are kept on the input side (enclosures and types).

### Supplying facts to review

- `ReviewContext` gains `harness_facts` (for example `pull_request_state`, `local_worktree_head`). Without a link, these items are absent altogether.
- At review time, tracked results are used if they are recent enough. If they are old, a short-timeout refetch runs, and if that fails the facts are passed with a stale mark.
- Updating facts does **not** change `EvidenceStamp`. The stamp identifies real-user evidence only.
- The review instruction is one sentence in general terms. It says:
  - facts are evidence of state, not approval;
  - they can be used to check the preconditions of a state;
  - absence of a fact does not mean the condition is unmet;
  - stale facts are weak evidence.
- A future option is to check procedure preconditions (for example "merged and head matches") in code, through the conversation procedure step. This is out of scope now.
- The review input manifest (planned) includes a hash of `harness_facts`.
- (2026-12-18, see the [ADR 0033](0033-file-tool-path-boundary.md) amendment) A `gh pr merge` review may also carry `run_verification`: values the harness parsed in code from the same run's own `gh pr view` and `gh pr checks` results. This does not adopt the rejected "self-report" alternative: agent-written text is still never evidence. The item is weaker than `harness_facts`, because the agent chose the command, its environment and the `gh` it ran. It does not depend on a link or on `[pull_requests] enabled`, and it does not change `harness_facts`.
- (2026-12-22, see the [ADR 0033](0033-file-tool-path-boundary.md) amendment) The same merge review may also carry `evorch_final_reviews`: the verdict lines the harness extracted from the current completed outputs of the final Reviewers registered under the merging run's parent for that repository, pull request and head. It is separate from `run_verification` and does not replace it: the CI item is what the run's own `gh` calls showed, while this item records only what those registered Reviewers themselves declared for that head. It is not a GitHub review decision, a CI result, permission or a proof of the goal or safety, and a parent's or Worker's account of a verdict is still not this source. It does not depend on a link or on `[pull_requests] enabled`, and it does not change `harness_facts` or `run_verification`.

### Local worktree HEAD

- The harness may read `local_worktree_head` through git.
- But a PR is not necessarily in the repository at the project root, since there can be allowed directories (ADR 0032) and several worktrees.
- So the harness matches the PR's head repository and branch against the remote and branch of each directory the thread can touch (project root, worktrees, allowed directories) to identify the checkout.
- **If the match is not unique, `local_worktree_head` is not supplied.** The harness does not guess.
- The detailed matching method is undecided (see open items).

### Settings

- `[pull_requests] enabled = false` (opt-in).
- Also settings: polling intervals, the log-excerpt limits, and whether facts are supplied to review. Names and defaults were fixed during implementation.
- Auto fix is a per-PR toggle, plus the global switch described above.

### Staging (ordered)

- **Phase 1:** linking (explicit and candidate offers), fetching, GUI display, and supplying facts to review.
- **Phase 2:** CI-failure notices, manual send, and per-PR automatic notices (including waking finished runs). An older Phase 3 plan (automatic resumption under a global setting) was merged into Phase 2.
  - The order is: title display → storage and outbox generalisation → (log source ∥ delivery) → coordinator (push matching, auto fix decisions, manual send, count limits and cooldown, global switch, link-time relaxation) → GUI (PR bar, CI-failure expansion, auto-fix toggle, harness cards, notifications).

### GUI

The status and actions are at the bottom of the screen. Three mock layouts were compared, and option A was chosen.

- **PR bar:** directly above the conversation input (composer). Collapsed, it is one line. Expanded, it grows upward. Its maximum height is 40% of the conversation area. Narrow screens are not considered. It expands when CI fails. It shows the check list, head SHA, and merge state. Its action row has refresh and Unlink. (There is no "Link…" button; new links and relinks use the thread's context menu and candidate chips.) The "send to agent" action and the auto fix toggle are Phase 2, so they are hidden in Phase 1. The bar shows the PR number and title, and the branch goes into the detail view.
  - Since a PR belongs to a thread, the bar stays visible while a subagent's transcript is open.
  - **PR card (tabs):** the bar stays, and its expanded content gets three tabs: Overview (default; the PR description rendered as Markdown), Checks, and Details (branch, head, local HEAD, fetch time). The repository, title, review state, diff totals, and any mismatch between status and local checkout always show outside the tabs. Tab content has a fixed height (about 120 pt, within the bar's 40%) and scrolls inside only. Narrow widths wrap. The selected tab is GUI-only state, and nothing is sent to the core. When CI turns to failing, Checks opens. This is distinct from option C (merging into a Diff tab), which was rejected.
- **Thread list:** a PR badge on each row (#number and ✓ / ✗ / ● / merged).
- **Candidate PR:** chips directly under the output of `gh pr create` (Link PR / Ignore). The manual "Link PR…" also goes into the thread name's context menu.
- **Harness notices:** shown as cards tagged `harness` in the transcript, distinct from user messages and agent messages.
- **Notifications:** CI failed, merged, and auto-fix limit reached.
- **Theme:** the merged-state purple is Graphite `#a371f7` and Tokyo Night `#bb9af7`.
- Pixel-level detail is left to implementation.

Rejected layouts:
- Option B (a dedicated PR panel): the eye leaves the conversation and cannot see subagents at the same time. A detail panel supplementing the bar could be added later.
- Option C (merging into a Diff tab): does not fit the default left-column width, and is hidden among the same tabs as notifications.

Behaviour fixed during implementation:
- Fact adoption is decided by the newer and older `success_seq`.
- Only the owner process of a thread fetches. A non-owner process only displays. GUI actions go through `chat_permit`.
- When `gh` returns no checks (null), `checks_complete = false` is used, and this is never treated as success.
- Failures are reported through a fetch-status change, and no PR-specific diagnostic is emitted.
- Review information is the review decision only (no review bodies or counts). The PR description and the diff totals are kept separately from facts, for display only.
- The review anchor is the lifecycle revision.
- Web and upload reviews use only the snapshot.
- Phase 2 counts as attributed only on successful completion of `git push` and `gh pr create`. Read-only `gh` calls and dry runs (including abbreviations) are excluded. That is a different class from the refresh triggers of Phase 1.
- Ready and cancel for a reservation are guarded by compare-and-swap on the reservation revision, to prevent ABA (migration v52).
- The GUI "External commit" label comes from the coordinator's attribution (Unknown). A match with local HEAD alone never counts as the agent's.
- When the global switch is off, the GUI shows "Off by settings". Manual sends still work.
- The limit-reached notice is at-most-once. If the process dies between claim and GUI receipt, the notice is lost. Avoiding duplicates was judged more important.
- Ownership is decided when the worker adopts the claim. If ownership moves while queued, one item may appear in the old owner's window. This is accepted.

Alternatives considered and rejected:
- **Minimal fetch-at-review-only, no tracking:** simpler, but cannot drive the GUI or CI notices, and every review waits for an external call.
- **Have the agent run `gh` and self-report:** claims cannot be verified, and they cannot be given to the reviewer as facts. The later `evorch_final_reviews` item is not this alternative: its source is the registered Reviewer run's own completed output, which the harness reads from its in-memory registry, and a Worker's or parent's transcription of a verdict stays a claim.
- **Webhook or GitHub App:** requires a public endpoint and an app install for a locally run evorch, and more token and secret management.
- **Agent-facing tools (`pr_link`, `pr_status`):** adding tool specs mid-run breaks the cache contract, and linking would become an unverified claim.
- **Calling the GitHub API directly:** would require evorch to hold a token. Authentication is left to `gh`.

## 6b (PR-A): revision of automatic linking (#1729)

This revision matches the PR-A implementation (merge commit `5dbddce4`). The earlier decisions above stay as history, except where listed here.

1. **Exception to "no fetching without a link":** when an eligible `gh pr create` produces an offered candidate, the PR's provenance is queried **once** before linking. This is not continuous tracking of unlinked PRs.
2. The query uses `gh api graphql --hostname github.com`, and confirms the PR's canonical key, the viewer and author, the creation time, base and head, and the head repository.
3. Automatic linking does not guarantee correctness. It happens only when the code's constraints are met. It accepts only one exactly defined top-level shell invocation of `gh pr create` (with an optional absolute `cd`, repository selection, arguments, and a trailing `2>&1`), where `args` is empty, the call is not interactive and is unsandboxed, the working directory is absolute, and the shell and core share the `gh` authentication and environment. The output must be complete, with no missing or truncated parts. Only exit code 0 on creation, or exit code 1 for "already exists", is accepted. Timing uses the shell event's time. The head branch and repository are matched against the checkout of the directory where the call ran (the SHA is not matched). A candidate must already have been offered. If GitHub's response matches the offered open PR, base, and head, the lower bound on creation time is dropped (the upper bound and the viewer/author match remain). Origin is recorded as `automatic`, with the source run and call IDs. Auto fix is not opted in automatically.
4. If any condition fails, or the match fails, nothing is linked and the candidate remains. An interrupted query is not retried.
5. **Replacement:** the rule "one active link per thread" is void after 6a. A thread may have several active links, but the same PR is never linked twice. Relinking the same PR manually ends the automatic link as `relinked`, and links to other PRs remain. Unlink ends only the selected link. The list is capped at 256 entries.
6. A GUI change showing `auto` on tool cards, chips, tabs, and hover is planned (PR-B).
7. Limits: command forms that are not accepted (including a real case with `| tail`) remain candidates. Job output over 32,764 bytes is not treated as complete. If the `gh` account switches between the shell call and the query, or two parallel workers use the same account and branch, a misattribution cannot be excluded. A branch match is not a SHA match. The environment checks cover only the authentication and repository variables, `GIT_CONFIG*`, and the `PATH`, `HOME`, and `XDG_CONFIG_HOME` conditions. They do not check every `GIT_*` variable.
8. The completion of 6b is recorded after PR-B.

## Consequences

- Review of a thread with a link can use PR, CI, and local HEAD state as evidence. Refusals caused by invisible state are expected to fall. The actual reduction has not been measured.
- The mechanism depends on `gh` authentication. Missing or failed authentication becomes a diagnostic, and facts are treated as stale or absent.
- Polling frequency affects GitHub API rate limits. Intervals and backoff limit this.
- The change adds a table, a periodic fetch in the runtime, a review input item, and GUI screens.
- Automatic notices increase agent work. They are limited by: one notice per SHA; 3 per PR with a 10-minute cooldown; the wake guard of 20 per source; per-PR default off; and the global switch.

## Open items

- The detailed method of matching a PR to a checkout when several directories exist.

## Known limits and remaining issues

- When different owners track the same PR in different threads, fetching is duplicated.
- Grandchild `gh` processes are not killed.
- Remote aliases such as `ssh.github.com` are not matched. A checkout whose branch refers to a fork remote is not matched either.
- No contract test covers the head changing while checks are being fetched.
- The inherited-pending list has no cursor (only the first 1000 entries).
- When the same seq is adopted, one fetch is brought forward.
- No integration test covers actual routing fallback or actual CAS rejection.
- No test detects a notice delivered to the wrong live run.
- The effect of the review prompt and facts on the judgments of the primary and fallback models has not been evaluated.
- The `evorch_final_reviews` item of a merge review records only what the registered final Reviewers declared for the head; it cannot exclude a Reviewer copying a line from a request or from the Worker's output, does not prove that the diff was inspected, and does not decide C1 or whether both roles were covered.
- The 180-second stop of `pull_request_review_cache` recorded earlier could not be traced in CI records.

## External references

Other tools were surveyed: Copilot CLI's `/pr fix ci` (started by the user), Cursor Cloud Agents (responds to failed Actions on its own PRs under conditions), Conductor's Checks view, Devin's CI Error Resolution template, Orca (links PRs to worktrees; an issue proposes starting an agent from CI failures, at the proposal stage with opt-in, cooldown, and filtering), and t3code (an issue only). Claude Desktop's auto fix is recorded as the behaviour the user described; no public source has been checked.

## Validation and limits

- Each PR's cache contract tests are registered in the cache-contract filter list and run in regression. In Phase 2, the append-only property of notices is verified by the auto-fix and notice-delivery cache tests.
- The effect of the review instruction and `harness_facts` on actual model judgments (fewer refusals and no increase in wrong approvals) has not been evaluated. A comparison of the primary and fallback models is needed.
- The "about 10%" and "33 cases" figures were provided by the user's classification. They were not recounted from the store when this ADR was written.

## Related

- [ADR 0003](0003-cache-first-context-engine.md): the append-only cache contract.
- [ADR 0011](0011-release-and-diagnostics-ops.md): requires user confirmation before creating GitHub issues. That is a different case, since this ADR writes nothing to external services. It is cited as a precedent for operating `gh`.
- [ADR 0022](0022-parent-child-tree-addressing-and-nested-delegation.md): parent-child and derived threads (the premise for inheritance of links).
- [ADR 0032](0032-project-allowed-directories.md), [ADR 0033](0033-file-tool-path-boundary.md): allowed directories and escalation review.
- [ADR 0035](0035-advisor-consultation-boundary.md), [ADR 0040](0040-advisor-stuck-point-triggers.md): the boundary between the reviewer and the advisor. Facts are not approval.
- [ADR 0036](0036-thread-replay-evaluation.md): precedent for internal notices through `deliver_notice`.
- [ADR 0041](0041-thread-context-reference.md): a constraint on finding thread-level information from run naming conventions (relevant to where links are stored).
- [ADR 0042](0042-event-driven-waits.md): the policy of driving work by events, not fixed sleeps.
- [ADR 0044](0044-lane-threads.md): the durable lane outbox and the per-source wake guard, the basis for delivering and limiting CI-failure notices.
