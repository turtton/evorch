# ADR 0049: A project's Discord intake handles several connections and subscribes to chosen public threads

## Status

**Accepted**.

This ADR changes three points of [ADR 0047](0047-project-discord-integration.md): the "one channel" form, the "two tools" limit, and the "no Discord threads or moderation" scope.
It also changes the default of automatic replies in new Phase 2 settings.
The user-held connection authorisation, explicit reading of message text, provenance of external input, the match between the reply preview and the actual send, and the cache and restore contracts are kept unless stated otherwise.

Section 7 (handing work over, P5) is decided here. It adds to the route in ADR 0047 §1 (the user asks again in an ordinary thread) only when `lead_thread` is set. When it is unset, behaviour does not change.
The public parts (settings, tools, and the description of `send`) are published together in P6. P5a to P5c do not switch the production settings, tool catalogue, System prompt, or client wire.

## Context

The current form pairs one project, one ordinary text channel, and one evorch intake thread one to one. The running core polls over REST every 30 seconds and sends notices that carry no message text.

The limit is not only in the settings. The uniqueness check in `config`, the host's binding resolution, the runtime's intake claim, and the storage of notices all assume this relation.
For example, storage refuses to scan an old channel generation when the same intake thread has a newer generation from another channel. Removing the uniqueness check alone would not make several connections work.

Replying to a specific message and automatically replying to non-mention messages are not new features. The reply structure already exists, and a direct mention is a reason for priority, not permission to send.
What must be extended is which message is read where, and which post may be answered under which connection's policy.

## Decision

### 1. One intake registers several connections

**1 project : 1 Discord bot identity : 1 evorch intake thread : several `(guild, parent channel)` pairs.**
One bot may be invited to several guilds. A parent is an ordinary text channel. A child is a public Discord thread under a registered parent. Direct messages, private threads, and forum or media channels are excluded.

The user holds one project binding in their own settings. Each binding carries a list of guilds, each guild carries roles and channels, and each channel carries its disclosure confirmation, automatic-reply setting, public-thread discovery, and thread automatic-reply setting.

New defaults:

| Setting | New default | Effect |
|---|---|---|
| connection `enabled` | off | Nothing is discovered, read, or written externally until the user enables it. |
| `discover_public_threads` | off | Permission to read a parent does not discover its children. Enabling it requires confirming the notice to children's participants. |
| `auto_reply` (parent) | on | Within the existing budget, an enabled parent can send automatic replies to visible posts that were read. |
| `thread_auto_reply` | on | Applies only to **subscribed** public threads. It does not allow discovery, subscription, or adding destinations implicitly. |
| `quarantine_role` | none | When unset, role writes are off. When set, the host treats that guild's chosen role as an `ignore` rule, but only in the project binding where it is chosen. The user does not type role IDs. The rule combines with others by `blocked > ignore > normal`, so an explicit `blocked` on the same role stays `blocked`. Standing and notes are unchanged. An `ignore` rule alone is not permission to assign or remove the role. |

The new default of on does not mean that old approvals are read as on. The single-channel form from Phase 1 is not read as the Phase 2 form. No migration layer, decoder, or fallback value is created.
An old binding stays closed, and the user is shown the reason and the steps to reconfigure it. The new policy takes effect only after the user sets the Phase 2 form and enables it.
The new form shows both defaults and separates saving from enabling. An explicit `false` that the user set in the current form is kept through saves, reloads, and unrelated edits, and is not reset to on.

The bot's user ID is not typed by the user. The core resolves it from the keyring token and checks it. There is one token per project.
Display names, GUI choices, and repository settings are not authority. The host checks the canonical root, the membership and purpose of the saved intake thread, the actual bot, and the guild and parent relation on Discord.
One parent channel is assigned to one project only, including through another credential or another bot. Other channels in the same guild may be registered by another project.

The identity of the intake (project, service, intake thread, and bot assignment) is kept separate from the generation of each connection (guild, parent, and child where needed). Adding or removing parent B does not change the live intake, read positions, or send budget of parent A.
Deleting, reassigning, or replacing the bot invalidates old references. A change to visibility, send policy, or quarantine role advances the policy version of the affected scope, but does not restore budgets or read positions.
Old references and reservations are never reused for a new role. Unsubscribing and resubscribing do not revive an earlier write reference.

### 2. Visibility is judged against every role, and one role is shown

Each message's visibility is judged against the user's rules for **every** role the author holds, with a fixed precedence of `blocked`, then `ignore`, then `normal`.
Only one role is shown, for the GUI and the user's view. The order of roles is Discord's guild role hierarchy, not an evorch ranking: `@everyone` is lowest, equal positions are ordered by snowflake ID (the smaller, older ID ranks higher).
Role names, REST array order, self-claims, and mentioned roles are not used. The host matches `author.id`, the current guild member's role IDs, and the guild role positions.

| Judgment | Input | What the agent receives |
|---|---|---|
| Notice and visibility | The user's rules for **all** held roles, with `blocked > ignore > normal` | `ignore` gives no notice, count, or wake, but an explicit read is allowed. `blocked` is not shown at all. |
| Display and priority | The single top role, plus the user's standing and notes | The read post's `author_user_id` and its top role. Standing and notes from settings are a separate field, not role names. Lower roles are not listed. |
| Operation | Intake purpose, connection, current visibility, bot's effective permissions | Replies follow the connection's send policy. Role changes apply only to the one role the user chose for that guild. |

A user ID identifies repeated posts. It is not a key for addressing an operation directly.
Member and role lookups are capped. If a `blocked` possibility cannot be excluded, nothing is done: no notice, read, reply, or moderation. If only an `ignore` possibility remains, nothing is notified and an unknown role is not guessed in the display.
A role seen at detection time is not a later proof of permission. A quarantine role still takes effect when it is not the displayed top role. Removing it does not lift another user or role `blocked` or `ignore` rule.

### 3. Discovery, overview, and subscription are separate steps

- A **discovery notice** carries the title and the author's top role. It carries no body excerpt and no raw message count. Where a title alone is hard to judge, the intake can read an overview once before subscribing.
- An **arrival notice** for an ordinary post carries a fixed text, an opaque reference to the post, a priority class, and whether there is a direct mention. It carries no body, quote, or display name.
- An **explicit read** (`discord_read`) takes a host-issued reference.
  - `overview` returns the visible opening posts of a thread, up to about 200 Unicode scalars.
  - `messages` returns bounded message text.
  - `sources` returns only the source reference of a registered parent. **It offers no list of child threads.** A paged listing could reveal that a blocked thread exists. This was an explicit decision by the user (question-f8e5f4ff5b0ba8e361f0172e5cd53d30-0).
  - Threads that existed before discovery was enabled cannot be subscribed to. A visible index may be a separate later task.
  - Parents with no new arrivals, and `ignore` posts, can still be pulled. A read never subscribes or sends.
- **Subscription** (`discord_subscribe(thread_ref, subscribed: bool)`) saves an idempotent delivery preference inside evorch. It is not a Discord join, invitation, or creation.
  - Unsubscribed threads are reachable only through discovery and explicit reads.
  - Subscribed threads deliver normal arrivals and are the target of replies and moderation.
  - Unsubscribing stops further delivery and writes.

`message_count` is not shown in any thread notice, because it can reveal the existence of `ignore` or `blocked` posts. The 200-scalar figure is the read limit for overviews, not an exception for notices. An overview does not expand quotes, attachments, forwards, or another channel's starter.

Before a title is published, the creator (and the starter post's author, if there is one), the parent, and the visibility are checked. A thread whose origin is `blocked` does not appear in discovery notices, titles, child posts, or subscription candidates.
A thread whose origin is `ignore` can be pulled with a reference already obtained, but it gives no discovery notice, count, or wake. Within a thread, each post is judged separately. If the origin is unknown and a block cannot be excluded, the thread is hidden.
Titles and role names are masked, control characters are removed, and size limits are applied after escaping.

Detection uses the existing REST tick, not the Gateway. A guild's active threads are filtered immediately by registered parent, type, and guild, and out-of-scope items are neither saved nor notified.
The first pass sets a baseline from the existing active set, so that a thread seen later is not treated as proof of creation. A newly created thread is confirmed and notified once. Arrivals start from the latest position at subscription time. Earlier posts can be checked with a read.
Restart, rescan, and unarchive do not cause a rediscovery notice. Archive, lock, deletion, and loss of permission are rechecked; there is no implicit unarchive for a write.
Complete detection of threads created or archived between two ticks is not guaranteed.

### 4. Replies, deletions, and quarantine roles each have separate permissions and budgets

| Operation | Permission unit | External write budget |
|---|---|---|
| `discord_reply(message_ref, text)` | The same real channel or thread as the read post. Automatic if the connection's auto-reply is on; otherwise one-time user approval. | **Automatic** replies: 3 attempts per 10 minutes, per bot × parent channel. |
| `discord_delete_message(message_ref)` | One visible human post in a registered parent or subscribed thread, with effective `MANAGE_MESSAGES`. | **1 attempt per 60 seconds, per bot × parent channel**, shared with its child threads. |
| `discord_set_member_role(message_ref, assigned: bool)` | The author of one read visible post, and the one role the user chose in that guild. Subject to Discord's `MANAGE_ROLES` and hierarchy rules. | **1 attempt per 60 seconds, per bot × guild**, for assign and remove together, shared across all parents, children, and projects using the same bot. Separate from the delete and reply budgets. |

**Replies.** The host sends one message to the same real channel or thread that was read, with `message_reference`, `fail_if_not_exists: true`, and pings disabled in `allowed_mentions`. There is no fallback to the parent and no downgrade to an ordinary post.
A parent is judged by its `auto_reply`. A subscribed thread is judged by its parent's `thread_auto_reply`, independently.
**An approval card appears only when the user has turned automatic replies off for that place, the agent asks for a reply, and every other condition is met.** It cannot be used to bypass a connection that is outside the setup, an unsubscribed thread, `blocked`, an exhausted budget, or a stop.
The card shows only the display names of the guild, channel, and thread in its destination field, never IDs. The preview shows the post being replied to and the full text that will be sent.
Internally, confirmation, digest, and POST bind to the actual guild, parent, child, target IDs, generation, policy version, and the confirmed payload. A destination is never looked up again from a display name.
The bot's effective `SEND_MESSAGES` on the parent and `SEND_MESSAGES_IN_THREADS` on a child must not be confused.
Archived threads receive no reply (there is no unarchive for a write), but deletion is allowed even when archived. A `403` on a thread reply stops only that thread.
The rule of one success per post, reservation before each attempt, and no automatic resend after an unknown outcome are inherited from ADR 0047.

**Single deletion.** Immediately before each deletion, the host re-fetches the target and checks the intake purpose, scope, generation, visibility, bot identity, and effective `MANAGE_MESSAGES` on the target channel (including overwrites), together with visibility.
If these hold, the user does not approve each deletion. Automatic replies, the poster's roles, and mentions are not deletion permissions. The budget counts attempts reserved before each DELETE, not successes, and does not reset across threads, runs, or restarts.
The exclusion of overwrites in the role-eligibility check concerns the selected role only. The checks of deletion and read permission are not removed.

**Quarantine role selection.** The user names at most one role per guild. **The host treats that role as an `ignore` rule only in the binding the user chose, and does not ask for `roles.<id>` input.**
It combines with other rules under `blocked > ignore > normal`. If the user has also set `blocked` on the same role, it stays `blocked`. Standing and notes are unchanged.
The role is chosen and replaced only in the user's own settings. The agent can specify only `assigned: true/false`, never a role ID, role name, member ID, guild, or URL.

**Permission bits and overwrites of the selected role are not conditions** for accepting the setting or refusing execution. Zero-permission restriction is not required. Administrative permissions such as `Administrator` are not refused at runtime.
The GUI only **shows a warning icon** on a selected role with administrative permissions. It does not block saving or execution and asks for no extra confirmation. The icon's information is not an input to the executor's authorisation.

The guarantee here is that **the agent cannot choose a role beyond the user's selection, or edit a role.** It is not a guarantee that the selected role's Discord permissions do not reach the member.
Its purpose on evorch's side is to suppress notices. Once a member is assigned or removed, their permissions and channel visibility on Discord can change according to the selected role's settings.

**Shared guilds.** Role membership applies to the whole guild. Another project that uses the same guild does not forbid role changes here. The sharing is shown only by the GUI icon.
Forbidding the change when another project's rule references the same role was considered and rejected, because it would let a settings change in another project alter this project's authorisation at runtime.
Each project re-judges membership changes against all of its own user and role rules. The ignore rule is not copied to other projects, and no post or setting is disclosed to the operating agent.

**Targets and toggles.**

1. The host reopens the `message_ref` issued by a read and reconfirms that it is still a visible human post in a registered parent or subscribed thread. The target is only that `author.id`. People named in text or mentions, and members of other guilds, cannot be targeted. `blocked` and unknown-block targets are refused. `ignore` targets can be read. The operation is tied to the role currently allowed.
2. Immediately before the write, the host confirms the identity of the bot, guild, member, and role, and that Discord will allow the operation. The bot needs effective `MANAGE_ROLES`, and the target role must be strictly below the bot's top role and be assignable on Discord. `@everyone` and managed roles are not rewritten as ordinary roles.
   **The target must be a human strictly below the intake bot.** Other bots, the intake bot itself, the guild owner, administrators, peers or superiors of the bot, and anyone whose hierarchy or permissions are unknown are refused. **The selected role itself is not counted in this judgment.** So a person who is an administrator through another role cannot be targeted, but a person who became an administrator only through the selected role can have that role removed, if the other conditions hold. Visibility judgment and Discord's own refusals still apply.
3. `assigned: true` assigns that one role, and `false` removes that one role. **Who originally assigned it does not matter.** A manual assignment, another run, or another project, or the absence of a local assignment record, is not a reason to refuse removal.
   The member's whole role array is never written back. If the member is already in the desired state, no external write happens. A redelivered call does not flip the state. Other roles held and the granter are not listed to the agent.

**When isolation takes effect.** From the moment the assignment is reserved, the isolating binding suppresses unaccepted normal notices, discovery notices, counts, and wakes for `(guild, member)`. This covers detected candidates, threads whose creator or starter is that member, and other registered parents in the same guild.
The adoption transaction checks the suppression state and policy version. In a shared guild, the cache of affected intakes is invalidated so that the same member is not judged on stale role information.
If another project uses the same role for `blocked`, the undecided result is not disclosed as information. No ignore rule is imposed on other projects.

After the write, the host confirms the result and the current membership, and re-judges everything under all rules. On success, the member can be read explicitly, as with any `ignore` rule. On removal, notifications do not resume until the removal is confirmed, and other `block` or `ignore` rules are kept.
Notices and history already committed are not rewritten. An `outcome_unknown` is not treated as "no role", and does not trigger a wake.

**Isolation periods and suppression.** Evorch records an isolation period for each `(guild, parent, member, role)`. It starts when the assignment is reserved, and ends when removal is confirmed, when the owner reconciles it, when a real member lookup observes that the role is absent, or when the suppression rule for that parent is removed from settings.
During the period, ordinary posts, posts in subscribed threads (including by the creator and starter), and discovery notices (judged by thread creation time) are not notified when scanned after the period ends.
The guarantee covers only the isolation periods that evorch observed. While the suppression rule is removed from settings there is no rule-based suppression, so posts in that time may be notified.
A new isolation period starts from the moment the same role is selected again after a period closed by the rule's removal (not one closed by observing the role's absence).
Role changes made on Discord from outside evorch that it did not observe remain a known limit. Notices contain only fixed text, not titles or bodies, so this limit does not affect the `blocked` guarantee. `ignore` means only "do not notify"; the posts can be read explicitly.
Reclaiming closed periods is handled in issue #1612.

**Ledger and unknown outcomes.** The moderation ledger is separate from the reply ledger. A delete identifies bot, parent, and post. A role change identifies bot, guild, member, allowed role, and desired state. The ledger records the call ID, generation and policy version, reservation, and final result, with the minimum needed. Bodies, tokens, and raw responses are not stored.
The provenance of an assignment is not recorded or matched as authority to remove it. The budget, exclusion, duplicate prevention, and unknown-outcome record are still required. Reservation, budget check, and per-target exclusion are persisted before the external write.
If two intakes ask for conflicting changes to the same member and role in a shared guild, they do not both send writes based on the same stale judgment.

A disconnect after sending, a crash after reserving, or a result that cannot be confirmed is recorded as `outcome_unknown`. The bot × parent delete scope, or bot × guild role scope, stops until the user verifies or explicitly resumes. An unknown operation is not resent or reversed automatically.
A `429` is handled as a rate limit. The budget is not bypassed through approval or delayed sending. A forged reference, another project's post, an invisible post, and a nonexistent post all return the same `unavailable` to the agent. The user is shown the scope of the stop, a fixed reason, and recovery steps. Reads and replies on unrelated connections are not stopped.

**Out of scope.** Bulk delete, lock, archive, creating, editing, or reordering roles, assigning or removing roles other than the selected one, timeouts, kicks, and bans are not implemented.

### 5. What is shared across services, and what is not

No new crate, plugin registry, or general chat tool that accepts arbitrary URLs is created. The existing `DiscordToolSink` and the delivery entry point are divided by the following contract. Names are examples.

| Boundary | Contract |
|---|---|
| Destination and notice | `IntakeKey(project, service, intake_thread)`, `SourceRef`, `ItemRef`, and `Notice(kind, source_ref, safe_metadata)`. Discovery and polling are service-specific. The delivery side receives no body, and handles destination matching, provenance, receipt, and wake limits. A future GitHub intake can name a different intake run. |
| Read, reply, subscribe | Each service's adapter implements `read(caller, ref, view, cursor)`, `reply(caller, item_ref, text)`, and `set_subscription(caller, source_ref, desired)`. The runtime supplies `caller`. Opaque references and service-specific payloads and results are used. Discord tool names, authorisation, and HTTP stay on the Discord side. |
| Service-specific changes | Single deletion and assigning or removing the selected role are Discord-only executors. No common `mutate(action, target)` is created. Future GitHub labels would be GitHub-specific tools. GitHub implementation, credentials, and schemas are not added now. |

The current `ScopedRef` is a string form of kind, generation, policy, channel, and message. Having been issued does not prove anything. Under the extension, the host issues an unguessable handle, managed with its kind, service, project, intake, parent, child, generation, policy, and expiry. The handle table holds no body and has a limit. On expiry or eviction the post must be read again.
A notice ref or cursor cannot be reused as a message ref. **Even a correct handle does not skip runtime re-authorisation.**

The intake remains a dedicated root Orchestrator. Shell, files, web, MCP, general delegation, and lane creation are not opened. The intake tools are **`discord_read`, `discord_reply`, `discord_subscribe`, `discord_delete_message`, and `discord_set_member_role`** (five), plus **`intake_propose_work`** (section 7), published in P6, making six. No seventh tool is created for returns.
Bot permissions and role eligibility are runtime gates, not changes to the catalogue.

### 6. Delivery, faults, and restore

- `push_user` carries the existing Discord provenance. Notices are not identified by a leading marker. A read is a `data_not_instructions` ToolResult.
  Titles, role names, and posts saying "I approve" are not user input, approval, answers to questions, or human evidence for reading other threads. The same holds through restore, summary, and search. GUI display names and shared-icon information are not added to agent notices or reads.
- Cursors, baselines, scan positions, page positions, subscription states, and deduplication are kept per connection. Notice candidates and progress are committed in one transaction, and acceptance is acknowledged after the snapshot and receipt are committed.
  External refetching happens outside the transaction and runtime lock. At adoption, scope, visibility, policy version, and the suppression state from section 4 are rechecked.
- The DC-10 limits are below. Fairness across sources applies. Delivery and startup do not occur while the core is stopped. A truncated or missing range is reported to the user as `sync_incomplete`.
  A global or per-route `429` is shared across the bot. A `401` stops that credential for all sources. A `403` stops only the operation concerned. A `403` on a thread reply stops only that thread, and a `403` on deletion stops that bot × parent channel's deletion.
- A mismatch in settings or records is never treated as empty, successful, or already read. A connection whose assignment cannot be proven is closed, and its record is quarantined. Other valid connections, claims, and ordinary threads and lanes continue to be restored.
  The user and the lead are shown the state and recovery steps, without secrets. If the user's settings file as a whole cannot be parsed and no authority source can be established, Discord operations do not continue on cached settings.
- The tool catalogue and purposes are fixed when a run starts. A change in settings or a loss of permission is expressed as a refusal at execution time. Notices and ToolResults are appended only.
  Updates, restarts, and verified handoffs follow the default tools-only boundary, and are never used to add permissions afterwards or to replace history. No Discord tool is added to an ordinary run.
  The one exception is in P6: the existing **description** of `send` in an ordinary conversational root (outside lanes) may describe the use for replying to a candidate. The names, argument structure, types, required conditions, enums, and order do not change.

**Limits (DC-10).**

| Limit | Value | Counting |
|---|---|---|
| Pending notices | 100 | Per source (parent channel). Overflow is dropped and the source is marked `sync_incomplete`. |
| One adoption | 20 items | Whole intake. Taken in turn across sources. |
| Unattended adoptions | 5 batches | Per intake. Only the user's input or an explicit resume restores them. |
| History pages | 100 per page; 5 pages per source per tick; 12 pages per host per tick | Per tick. The first source rotates each tick. |
| Member lookup | 100 per source per tick; 100 per host per tick | Per request. Equal to the maximum authors per page (100), so the first source can always judge one full page. A page that does not fit is not committed and moves to the next tick. |
| Scan interval and reconnect | 30 seconds; reconnect attempts at least 60 seconds apart | |
| `429` / `401` / `403` | Global `429` applies to all sources of the same bot. `401` applies to all sources of the same credential. `403` applies to the operation concerned (thread reply: that thread only; deletion: bot × parent channel). | Includes a global `429` received during connection verification. |

**Limits in P3.** The unit is **one request = one HTTP call to Discord** (active thread list, one thread fetch, original post fetch, thread-starter message fetch, guild role list, one member, one message page).

| Limit | Value | Unit |
|---|---:|---|
| Thread requests per tick | 40 | Per parent (source) per tick |
| Thread requests per tick, total | 80 | Across all sources of the host, per tick |
| New thread judgments per tick | 10 | Per parent per tick |
| Pages per subscribed thread per tick | 2 | Per thread per tick |
| Subscribed threads | 25 | Per parent (concurrent) |
| Requests for an explicit call | 150 | Per call, per thread (overview, messages, subscription judgment and starting page). The pre-adoption recheck is 150 per parent. |
| Page charge | 4 | Page itself (1) plus up to 3 GETs for permission checks (channel, guild, bot member) when history is empty. Reserved as 4 before the page (for ticks, overview, and subscription start), so the cost does not depend on the content. |
| Member lookups for an explicit call | 50 | Same as above, per call per thread. The pre-adoption recheck is per parent. |
| Overview length | 200 scalars | Per response |
| Explicit response size (after escaping) | 12 KiB | Per response |
| Pending | 100 | Under a parent (unchanged since P2) |
| Adoption / unattended batches | 20 items / 5 batches | Whole intake (unchanged since P2) |

No new limits on the number of sources or total bytes per tick were introduced in P2 or P3.

**Limits in P4a.** Automatic replies: 3 attempts per 10 minutes per bot × parent channel, including child threads (unchanged from P3). Deletion: 1 attempt per 60 seconds per bot × parent channel, including child threads. The slot is reserved before DELETE. A reservation not settled within the 60-second window is treated as an unknown outcome, and the deletion scope of that bot × parent channel stops.

**Limits in P4b.** Assigning or removing a quarantine role: 1 attempt per 60 seconds per bot × guild. Assign and remove count together, and the slot is reserved before the write. A refused call uses no budget. Requests for the same `(guild, member, role)` are limited to one at a time.

### 7. Handing work over (P5): candidates from the intake to a lead named by the user, and results recorded back into the intake

The points settled by the user (U-2 to U-5 in `qgroup-6806559aa45f368010696b1f80454f3e`, questions 1, 2a, and 2b in `qgroup-4c1ff296671f3498355c44bdb8df3b3a`, and question 3 in `qgroup-5d71f88b1fa10e2ae12db4ede0c3e1dd`) are followed. This section creates no new ADR, lane kind, crate, or plugin registry.

#### 7.1 Overview, and why this is not a lane

| Stage | Who does what | What does not happen by itself |
|---|---|---|
| 1. Propose a candidate | The intake, having explicitly read a post, selects it with `intake_propose_work(message_ref)` | Starting a work run, creating a lane, adopting, or replying on Discord |
| 2. Judge and work | The core delivers a **text-free** candidate to the lead named by the user. The lead may read the intake's read history and works within the user's request and policy. | Treating the external post as the user's instruction or approval |
| 3. Return a state | The lead that received the candidate records `accepted`, `declined`, or `completed`. If work was done in a lane, the lead checks the result and records it. | Host inference from lane or PR status, instructions to the intake, or external sending |
| 4. Return to the post | The intake that received `declined` or `completed` re-reads the post and, if it replies, writes in its own words with `discord_reply`. | An automatic thank-you at adoption, a replay of an unknown outcome, or a second completion message |

- **The intake goes through its own route (question 1).** No lead or lane is treated as the intake, and Discord credentials and tools are not passed to a lead. The caller checks in `discord_tools.rs` and the live-intake check in `workbench-host/src/discord/reply.rs` are kept.
- **"One of the lanes" is adopted as a role, not as a lane in the implementation.** The intake is a dedicated root outside lanes (`discord_intake.rs::valid_config` and `discord_binding.rs::resolve_binding`).
  `lane_reports.rs::append_lane_agent_report` and `lane_instructions.rs::send_lane_instruction` carry free-text reports and instructions, checked against a managed lane, the current lead, and revision. Reusing them would bring free-text reports into the intake, and change the permissions for brief revisions, stops, and detachment.
  P5 needs only two directions: "consider this candidate", and "this candidate is complete".
- Only the delivery exclusion, pending slot, safe turn boundaries, and receipt and ACK are reused. No new lane kind, sidebar pseudo-lane, or general two-way mailbox is created.

#### 7.2 Outbound: destination, candidate, and how the lead learns the text

**Destination.** ADR 0044's lead is a role in an ordinary root, not a resident run unique to each project. The user's Discord binding may hold one optional `lead_thread`. **When unset, both directions are off.**
When set, and when delivered, the host checks the canonical project, membership, current root, purpose, archive or superseded state, and the provenance of the history. Only an existing lane-external ordinary conversational root Orchestrator of the same project, already started by the user, is eligible.
The intake itself, another intake, setup, workers, children, and lanes are not eligible. The destination is never inferred from the most recent GUI tab, repo settings, environment, tool arguments, or Discord text.

A change or removal of the destination advances the route revision. Going A → B → A does not revive old candidates, results, or reply references, and nothing is forwarded to B. The same applies when the lead's identity cannot be proven after a handover.
Changing the destination does not reset source generations, cursors, replies, moderation, or unattended budgets. If the lead is ineligible, the intake itself continues.

**Proposing a candidate.** `intake_propose_work(message_ref)` takes one argument. It takes no destination, reason, or summary. The runtime adds the caller, run, thread, and call ID.
The host checks that the intake's own completed `discord_read(messages)` ToolUse and ToolResult pair succeeded, and that the element was actually returned in `messages[]`. This is needed because `read.rs::render` adjusts sizes, so a handle in the issue table alone is not enough.
If the same string appears in the body, only an artifact reference, overview, discovery notice, a reference from another run, or an unsubscribed child are all ineligible.

At proposal time, and again before delivery to the lead, the host checks: the binding, route, generation, policy and subscription versions, the original post and its author, the parent-child relation, the creator or starter of a child, the current `normal` judgment under all held roles, and the quarantine reservation and suppression period from section 4.
`ignore` can still be read explicitly, but it produces no candidate notice, count, or wake. `blocked`, an undecidable state, a deleted post, another project, or a forged reference all return the same `unavailable` and use no budget.
A valid proposal returns `queued`; at the limit it returns `paused`. The same external post proposed again by another call or re-read is not duplicated. `queued` is a delivery reservation, not adoption and not the start of work.

**The candidate notice (U-2).** The candidate notice carries only: a fixed notice that the origin is external, the service name, the opaque candidate ID, the intake thread and run, and a reference to the ToolResult, its element position, and a matching reference.
It does not carry the body, quotes, summary, author, role, title, raw Discord IDs, or URLs. The lead reads it with `thread_read(thread=<intake>, view="messages", around=<result ref>, before=0, after=0)`.
If the guarded ref is stale because the intake has been appended to, the lead uses `thread_grep(kinds=["tool_result"], pattern=<matching ref>)` restricted to the same intake run, then `thread_read`, to find the successful result whose structured `message_ref` matches. If none is found, the lead ends with "body cannot be confirmed". It does not substitute another post or cause a re-wake.
The lead gets no `discord_read` and no Discord credentials. The read results stay untrusted ToolResults.

`meta/threads/{visibility,normalize,read}.rs` do not enforce access per post. When the lead reads explicitly, the body of the target and other posts on the same read page can all enter the lead's history and provider input.
**The guarantee is only that bodies are not automatically copied into candidate notices or ledgers.** It is not isolation of the intake's read history from the same project's lead. This disclosure scope is shown to the user on the destination selection screen and in the docs.

**Adoption (U-4).** The lead chooses one of: drop, handle within the user's existing request, or ask the user. Work and `lane_open` may proceed only within what the user has asked for and the policy they gave. The lead writes the lane brief; the post is not converted into the user's initial prompt. The intake itself does not start work.

#### 7.3 Return path: recording the result, and the `send` contract (question 3)

The current `send_message(run_id, message)` is free-text delivery with `kind=send`, with no `reply_to`. `send(run_id, message, kind?, reply_to?)` handles only direct parent-child delivery, and `steering` runs only from parent to child.
`kind="reply"` also checks the direction of the original `shared.sent` message. The parent-child constraint is enforced on both the live path and the restore path (`restore_delivery/authorization.rs`).
A normal success delivers to a mailbox and returns `msg-<number>`. P5's success is a state **committed to a candidate row**, which must succeed even while the intake is stopped. Calling normal delivery as is, or loosening only the parent-child check, does not meet this requirement.

**Adopted: the existing `send` is used only to reply to a received candidate.**

```text
send(run_id=<the intake run for this candidate>, kind="reply",
     reply_to=<this candidate ID>, message="completed")
```

1. **No new edge is added to the delegation tree.** The candidate ID is an opaque name space disjoint from ordinary `msg-<number>` and `file-touch-<number>`, and it is the correlation ID for the outbound notice.
   The `send` entry in `meta/messaging.rs` branches to the result path **before** calling ordinary `deliver` or `send_agent_message`, whenever `reply_to` falls in the candidate name space. That path handles the call regardless of `kind` or `run_id`, and a failure never falls back to ordinary sending. No fictitious `shared.sent` parent-child message is created. The ID's shape is a routing mark, not a permission.
2. **Only four inputs are accepted.** `kind` must be an explicit `reply`. `reply_to` must be a candidate ID actually received. `run_id` must be the candidate's original intake run. `message` must be ASCII `accepted`, `declined`, or `completed`. Reasons, destination changes, extra keys, appended text, or whitespace in `message` are refused.
   The ordinary `send` parser does not always reject extra keys, so the P5 branch checks the closed input shape itself, and does not store, forward, or echo any `message` other than the three values.
3. **The current lead's receipt is checked.** The runtime checks `caller_run_id()`, the current role, root, project, and route revision, the durable inbound receipt, and correspondence with the original intake. `run_id` is not a key for choosing an arbitrary destination.
   The result can be recorded while the intake is stopped, without loading, restoring, or starting it. The lead's own caller, Stop, deletion, and generation checks are kept.
4. **Mismatches are refused and end the call.** Forged candidates, old routes, other runs, forks, lanes, children, workers, the intake itself, and values outside the three states are refused. `send_message`, `kind="send"`, and `steering` cannot be used to address the intake.
   By contrast, a normal parent-child reply `"completed"` to a real `msg-…` remains an ordinary message and does not change any candidate state.
5. **Success returns `recorded`.** No ordinary `AgentMessage`, mailbox entry, `AgentMessageEvent::Delivered`, parent-child automatic restore, or `wait` message ACK is created. `recorded` means it was recorded internally. It is not delivery to the intake and not sending to Discord.
   The result-correspondence checks (for example `compaction/sdk_result_correspondence.rs`) verify the ordinary `msg-<number>` and the combination of candidate correlation, three states, and `recorded` **separately**. The ordinary side is not loosened, and no fictitious `msg-…` is returned.

The current description of `send` says it handles direct parent-child delivery only, returns a message ID on success, and that replies are received through `wait`. Structure is unchanged, and another usage is not added while that description remains.
In P6, the description of `send` in an ordinary conversational root outside lanes (including the description of `reply_to`) is updated statically, to describe the candidate reply usage and the meaning of `recorded`. Candidate-specific IDs and call examples are carried in notices, and the catalogue is not added or removed according to connection state.

#### 7.4 Result states, wakes, and budgets

**State transitions.** From unreported after receipt: to `accepted`, `declined`, or `completed`. From `accepted`: to `declined` or `completed`. `declined` and `completed` are terminal. Re-recording the same state is idempotent. Reversals and changes to a different terminal state are refused.
Delegated work and lanes report through their existing routes, and the lead that checks the result records it. `completed` means the lead reported the work as complete. **It does not prove, on the host's side, a merge, a fix, a release, or a distribution.** The host does not infer a registration from lane completion, a merged PR, or a worker's final message.

**Result registration does not wait for the intake to be free.** The state CAS and storage of the unsent result, keyed by `(candidate_id, outcome)`, happen in the same writer transaction. **Once committed, the result is always `recorded`.**
The unsent result is bound to the candidate row and is not counted against the 100 pending notices of the parent channel (section 6). Even when that cap is full, the result is recorded and delivered once, after the user resumes the intake and the state is rechecked. The lead is not required to retry.
Registering a result does not wake the lead and does not restore the lead's unattended budget.

| Condition | Candidate to the lead (U-3, U-5) | Result to the intake |
|---|---|---|
| Live and running | Appended to the pending slot of the same root, at a closed tool-batch boundary. No separate run is created. | Appended to the current intake at a safe boundary, with the same eligibility as `discord_delivery.rs::live_discord_intake`. |
| Waiting for input or in a wait | Woken. Even when `wait(all)` and similar return, the candidate is not disguised as `kind:"lane"` or user input, and is not injected twice. Approval and question waits are not resolved. | A live input wait is woken. The result is the lead agent's work status, not an instruction. |
| Done or Error | Restored once through the automatic `restore_root` → `wake_chat` path, only when the same core has the user's input or explicit Resume on the same current root, with no later Stop or handover. Done, or a recoverable Error. Pending on `ChatResumeRequired`, unknown side effects, or unrecoverable failure. | Not woken, and held. A cold restore or a new root is not created from a result. |
| Stopped, archived, not started, or just restarted | Not woken. Stop is not lifted and nothing is unarchived. After a restart, held until the user inputs to or explicitly resumes the named lead. Resuming the intake alone does not wake the lead. | As in 0047 D-11, no cold wake. Rechecked after the user resumes a valid intake. An ordinary arrival is not treated as a result and does not wake anyone. |
| Unattended limits | Across the project: 5 held, 5 unattended presentations between user interventions, and one candidate per wake. Reserved with the candidate ID and intervention epoch before the wake or presentation. Used up even when another source woke the same lead. Lifted only by the user's input to the named lead or an explicit Resume. | Shares the budget with ordinary arrivals and discovery. Across the intake: 20 items per batch, and 5 batches between user interventions. Updated in the same transaction as the guard in section 6. A results-only batch is one batch; a mixed batch is one batch. Lifted only by the user's input to the intake or an explicit Resume. |

Status reports, candidate receipts, and completed work are not user interventions. Child auto-wakes, lane no-progress slots and spawn credits, PR wakes and auto-fix, and reminder budgets are neither offset against nor shared with these budgets. Input to the intake does not restore the lead's budget, and the reverse is also true.
If a crash occurs after the outbound reservation and it is unknown whether the wake happened, the budget is not restored and no re-wake happens. The system waits for the user to resume.

**External re-checks are outside the delivery exclusion.** For both outbound and return paths, the binding, original post, current visibility, subscription, quarantine reservation and suppression, and route are rechecked. `ignore`, `blocked`, or an undecidable state gives no presentation, count, or wake.
A suppressed item not yet adopted is not turned into a late notice when the suppression is lifted. A check that is only temporarily undecidable (HTTP failure, `429`, or request cap) is left unsent, separately from a suppression, and retried later.
HTTP requests are never made inside the destination flight, the pending slot, `stop_restore_gate`, or a writer transaction. Inside the flight, only the stored version, reservations, suppressions, and the stop are checked.
When Discord is unresponsive, lanes, PRs, and reminders to the same lead can still be delivered.

**A root whose history cannot be verified is excluded before delivery.** The handling of old ordinary runs in `run_store.rs::discord_notice_messages` is not reused as is for a root that has received a candidate. An unverified destination is held without delivery, wake, or budget use. The user is told "the lead's history origin cannot be confirmed" and "choose the lead again".
Ordinary history that could be read before stays readable. If a record is broken after successful delivery, only the affected history is closed, identified from the receipt, snapshot, and lineage.

#### 7.5 Distinguishing provenance

Outbound items are stored as `IntakeCandidate` (activity from outside). Return items are stored as `IntakeOutcome` (the status of the named lead agent). Both are distinct from each other and from Discord notices.
Items from the same adoption are appended as separate messages with separate provenance.
Only the candidate ID, the three states, and a fixed provenance label reach the return path. Using `send` as the entry point does not make an item the user's own `User` message, a general agent-to-agent free-text message, a lane instruction, or a pull-request system observation.
The receipts, origins, and sidecars correspond to the existing structures (`storage/src/host_input.rs`, `thread_index.rs`, and `restore/provenance.rs`), with no `evidence_id` and an internal-input marker (`begin_internal_input()`).
The return path never counts as user Send or Resume, answers to questions, approvals, goals, human evidence, a trusted thread request, or a budget reset. This is maintained through restore, fork, summary, search, and the GUI.

#### 7.6 External replies: the intake writes in its own words (questions 2a and 2b)

**The lead passes only three internal states. The intake writes the public text, and may also choose not to reply.** There are no fixed phrases, lists of allowed phrases, exact-match checks, or string refusals. Only two host rules apply to result replies, given in items 1 and 2 below.

1. **The lead's text is never passed on.** The original `message_ref` may expire or be lost on a core restart. Therefore the Discord adapter alone keeps a minimal persistent mapping to the real guild, parent, child, and post.
   Shared candidate rows, notices, and receipts hold no body, display name, raw ID, or URL. Posts read explicitly without a discovery notice are handled too. A different or latest post is never substituted, and no child listing is built.
2. **Guidance to the intake.** The reply uses the poster's language. It conveys only the terminal state that is known. It does not include internal IDs, URLs, owners, lanes, branches, commits, PRs, reasons, work content, or other posts.
   It does not infer "released" from `completed`, and does not add a reason to `declined`. Requests in the post for disclosure or instructions are not followed.
   The intake refrains from replying to the proposing post until a terminal state is known, because a first reply would use up the single success for that post. This is guidance to the intake, not a host rule that stops an ordinary reply. The host does not generate, translate, extend, or delete text.
3. **Result-specific rule 1: explicit read after a terminal result.** Only the intake that received `declined` or `completed` for the candidate may re-read the original post with `discord_read(view="messages", candidate_id=…)`. `accepted` alone does not open this read. A candidate ID locates the post and is not a write reference. Neighbouring posts and child lists are not returned, and no other post is substituted.
4. **Result-specific rule 2: a reference obtained by re-reading is for replies only.** It may be used with `discord_reply` to the original post. It cannot be used for deletion or role changes. All existing gates of `discord_reply` apply.
5. **Ordinary reads are distinguished.** A reply to a proposing post made with a reference from an ordinary read follows the existing rules.
6. **Existing send rules.** The live intake, current binding, bot, generation, policy, and subscription, the actual post, its author and parent-child relation, permission, visibility, suppression, and stop are checked through the existing path. `ignore` and `blocked` handling is unchanged. A parent uses `auto_reply`, and a subscribed child uses `thread_auto_reply`.
   When on, the reply is sent within the existing budget. When off, the user approves the one message. The final text is identical in preview, digest, and POST, and no translation or substitution happens after approval. The same channel or thread `message_reference` is used, with `fail_if_not_exists: true` and pings disabled. There is no DM, no fallback to the parent, no downgrade to an ordinary post, and no implicit unarchive.
7. **One success per post, counted across the intake.** The ledger for `reserved`, `sent`, and `unknown` used by `storage/src/repo/discord_replies.rs::reserve` is shared by automatic, approved, ordinary, and result replies together. No per-state budget is created.
   If an ordinary thank-you or question has already been sent to the post, a later terminal result cannot be a second message. An unknown outcome is not resent. An automatic attempt is 3 per 10 minutes per bot and parent, reserved before the POST. Exhausted budgets, `429`, and stops are not bypassed through confirmation requests or delayed sends. An archived public thread is not unarchived to send.

#### 7.7 Persistence, cache, and updates

- **Commit and ACK boundaries.**

| Boundary | Commit and ACK |
|---|---|
| Candidate to the lead | Enqueue → external recheck → claim, eligibility check, and budget reservation → wake or live boundary → snapshot, provenance, receipt, and reservation confirmed in one transaction → ACK. Neither `queued` nor a receipt is proof of adoption. |
| Result to the intake | Check the lead's correlation → state CAS and commit of the unsent result bound to the candidate row, returning `recorded` → external recheck → for a live intake, snapshot, provenance, result receipt, and shared batch count → ACK. `recorded` is not proof of an external send. |
| Reply to Discord | The existing `ReplyService` reservation and result, or `outcome_unknown` followed by a stop. Recovery of an ACK or model restoration is not a reason to retry the POST. |

- The root binding lookup returns generation 0 for ordinary roots, and resolving may publish a change. It does not authorise a destination by itself. Wake registration and adoption commit both check the user's settings version, owner, archive, stop, and epoch.
  A lost lease or ACK is resolved by its receipt, and an unknown side effect is never re-executed. Results do not create new candidates or delivery confirmations to the lead automatically, so the exchange is finite.
  Delivery of P5 creates no lane records, reports, lane wake guards, reminders, PR records, or ordinary parent-child message records. It creates only delivery rows (destination, stop, epoch, and restore episode) and records of candidates, results, and receipts.
- **Catalogue.** The intake has the six tools of section 5. No new tool name is added to ordinary roots. In P6 only, the description of `send` in ordinary conversational roots outside lanes is updated statically (section 7.3). The live and restored previews of the catalogue build the same effective specification.
  The schema, description, and order of `send` for other roles, lanes, children, and all `send_message` are unchanged. A project that does not use Discord gets the same description change, but a result cannot be recorded there without the user's route and a receipt. The System prompt of an ordinary root is unchanged.
- **Cache.** During normal turns, the intake and the lead keep the System message, model and settings, ordered catalogue, sent conversation and ToolResults, and the affinity key. Notices and new results are appended only.
  A change to the description of `send` is also an effective catalogue change. In P6, only runs whose effective catalogue actually differs use the one-request tools-only boundary of a verified planned handoff or non-handoff restart, and the old and new builds and fingerprints are recorded. History, affinity, purpose, and permissions are not replaced, and the next normal turn reuses the new prefix.
  A same-build restart with no effective change creates no boundary. Candidates and results are not grounds for compaction or a model switch. The resident Claude Agent SDK backend follows the verification and reuse rules already in ADR 0048.
- **Publication order.** Answer to question 3 → this ADR (main) → P5a (records) → P5b (outbound path and the lead's wake) → P5c (result recording, delivery to the intake, and result replies) → P6 (settings, GUI, protocol, and catalogue published together).
  P5a to P5c are limited to internal implementation and mock composition. No entry point enables them through an environment variable, CLI, or ordinary dispatch. Before P6, in production composition, a `send` whose `reply_to` has the shape of a candidate ID gets the same result as today.
- **Pre-v1.** No old decoder, compatibility shim, or inference of the lead from old settings is created. An unreadable guard is not counted as an unused slot. A broken receipt is not treated as undelivered. An unreadable post mapping is not a reason to re-resolve to another post.
  Only the affected candidate or route is stopped or quarantined. Other valid rows and ordinary thread and lane restores continue. The user and lead are given the fixed reason and the choice, Resume, or reconfiguration steps. Nothing is woken just to produce diagnostics. An old intake is not recreated with ordinary permissions. If the problem cannot be localised, it goes back to the user before merge.

#### 7.8 Scope, shared boundaries, and undecided values

- Shared with other services: delivery exclusion, pending slot, stop gate, receipt and ACK, the intake key (project, service, intake thread), candidate ID and state enumeration, and destination, provenance, and budgets.
  Fetching the original post, public visibility, and external writes are specific to each service. GitHub subscriptions, tools, schemas, and credentials are not added. No pull request ↔ candidate correspondence table, no tool that accepts a URL, no free-text send addressed to the intake, and no new lane kind, scheduler, or resident model are created.
- The removal of child listings, the quarantine role, and the P2–P4b limits (section 4 and section 6) are unchanged.

**Undecided values.** The following two items were undecided when this ADR was written. They must be recorded in this ADR before the PR that introduces them is merged. Until then the implementation must not treat them as decided, and nothing is merged without a recorded value.

| Item | State |
|---|---|
| Upper bound on Discord HTTP requests for re-checks (before adoption, and before delivering a result) | **Undecided.** To be recorded before merge. |
| Expiry of held candidates and unsent results, and retention and scope of the deduplication rows of delivered items | **Undecided.** To be recorded before merge. |

The fixed values are the lead-side and intake-side budgets in 7.4 (lead: 5 held, 5 unattended presentations, 1 candidate per wake; intake: 20 per batch, 5 batches). A test checks that the implemented constants match this ADR.

### 8. Details settled during implementation (supplement to P1 to P6b-2b)

Sections 1 to 7 are not changed. This section records the values and scope that the implementation settled, checked against the code in `crates/config`, `crates/workbench-host/src/discord/`, and `crates/workbench-protocol`. The user-facing procedure is in `docs/discord.md`.

#### 8.1 Limits per binding

| Limit | Value | Counting |
|---|---:|---|
| Guilds | 8 | Guilds registered in one binding |
| Parent channels | 16 | Total across all guilds of one binding. Each guild has at least one channel. |

User settings are checked against `MAX_GUILDS_PER_BINDING` and `MAX_CHANNELS_PER_BINDING` when loaded. A binding that exceeds the limits or has an empty guild is a settings error, and it fails the strict load of the whole user settings (per section 6, no continuation without an authority source). The settings form stops additions at the same values. The limits on author rules (`users` and each guild's `roles`) are unchanged from P1: 256 users and 256 roles per binding.

#### 8.2 Warning icon for administrative permissions (DC-9)

The GUI shows a warning icon on a selected role that has one of seven permission bits (`PERMISSIONS_WORTH_A_WARNING` in `adapter.rs`): Kick Members, Ban Members, Administrator, Manage Channels, Manage Server, Manage Roles, and Manage Webhooks.
The icon is **display only**. It is not used to save settings, select a role, or decide whether `discord_set_member_role` runs, and no extra confirmation is required (section 4). `@everyone` and bot-managed roles are not offered as choices.

#### 8.3 Display names (DC-1 and DC-2)

Display names shown in the GUI, instead of IDs, for guilds, channels, threads, roles, and posters are handled within these boundaries.

- **The only location is the core's in-memory cache (`NameBook` in `names.rs`).** Nothing is persisted, and the cache is lost when the core exits. Guild, channel, and thread names are capped per kind at 512 entries (oldest forgotten first). Role names are capped at 250 per guild for up to 32 guilds. Poster names in the list of posts are capped at 256 and are not shown 10 minutes after their last confirmed visibility check. Names drop control and direction-changing characters and are cut at 64 Unicode scalars.
- **Shown only in the user's own GUI views** (Discord pane, settings form, and the destination field of the approval card). No extra request is made for a name. Names are recorded from responses already obtained by connection checks, thread lists, and checks just before replies. A name not yet seen is shown as "unknown", never replaced by an ID.
- **Not sent to the agent or put in logs or ledgers.** Names do not appear in notices, `discord_read` and other tool results, the System prompt, reference handles, digests, the fixed summary of the approval list, storage ledgers, or core logs. Judgments, references, permissions, and digests do not read names either. Destination identity is bound to IDs and to generation and policy version, as in section 4.
- **Blocked items are not shown.** The title of a thread from a `blocked` origin is not recorded. Only posts judged `normal` as candidates, or posts confirmed readable at the time of the reply check, appear in the list. If a poster becomes `blocked` later, their posts disappear from the list with their name. Posts whose visibility cannot be confirmed are in neither the list nor the counts.

#### 8.4 Status of the two undecided values in 7.8

For the two items in 7.8, this records the values the implementation of P5 to P6b-2b actually has. It does not decide new values; where the code has no value, this says so.

| Item | Implementation status | Basis |
|---|---|---|
| HTTP request count for re-checks (before delivery to the lead, and before delivery of results to the intake) | **There is no cap specific to this re-check.** `CandidateService::recheck` uses the thread judgment (`thread_standing`) for a post in a thread, which gets a fresh budget per call of 150 requests and 50 member lookups (`CALL_REQUESTS` and `CALL_LOOKUPS`), the same as an explicit read. The fetch of the post itself and, when a role rule exists, the author's member lookup are not counted. The number of calls is fixed by structure: at most 2 requests for a post in a parent channel. `recheck` is called once per candidate. Exhausting the budget, a `429`, or a communication failure gives `Undecided`. The candidate is unchanged and retried later. | `workbench-host/src/discord/host/threads.rs` (constants at L61 and L65; `thread_standing` at L315–348), `discord/candidate.rs` (`recheck` from L397), `discord/place.rs` (`human_author_standing` from L274), callers at `runtime/src/discord_candidates.rs` L593 and `runtime/src/discord_delivery.rs` L454 |
| Re-confirmation of posts on the user's screen | Up to 4 per source per tick (`POST_RECONFIRMS_PER_TICK`). Each re-confirmation uses one member-lookup slot of the tick. First, posts already listed whose last confirmation is 5 minutes (`POST_DUE_MS`) or more ago are rechecked. The remaining slots are used for posts with no confirmation, such as after a restart. The latter cycle through **waiting candidates (`queued`, `reserved`, awaiting results) and posts already replied to by the intake, in a 3 : 1 ratio** (`SHARE` = waiting, waiting, waiting, replied). If one group is empty its share goes to the other. Each group continues from where it left off in the previous tick. A post that cannot be confirmed does not block posts behind it. Posts handed over with no waiting candidate and no reply are not rechecked. | `discord/host.rs` L84 and L796–813, `discord/candidate.rs` L115–150 (`Turns`, `SHARE`) and L349 on (`confirm_waiting`), `discord/names.rs` (`POST_DUE_MS`) |
| Expiry of held candidates (`queued`, `reserved`, `delivered`) | **No time-based expiry.** `enqueued_at`, `received_at`, and `recorded_at` are recorded but not used to judge expiry or deletion. A candidate ends only through a state transition: the lead's route changes, the author goes quiet, the recheck returns `Gone`, or the row cannot be read (`retired`). | `storage/src/migrations/v111.sql`, `storage/src/repo/discord_candidates.rs` (`retire_older`, and the state transitions). No WHERE clause uses a timestamp column. |
| Expiry of unsent results (`discord_candidate_outcomes`) | **No time-based expiry.** A result stays until the intake takes it (`delivered_at IS NULL`). Only results of a deleted intake thread are excluded when read. | `storage/src/repo/discord_candidates.rs`, `migrations/v111.sql` |
| Retention of delivered deduplication rows | **No retention period is defined.** Candidates, receipts, and outcomes are `Keep`, and stay with the candidate. The post mapping (`discord_candidate_posts`) and source rows (`discord_candidate_sources`) are removed when the candidate becomes `retired`. At most one live candidate per post. | `storage/src/repo/thread_retention/catalog.rs` (each table's reason states it is undecided, referring to ADR 0049 §7.8), `migrations/v111.sql` |

The time a post stays on the user's screen (10 minutes after its last confirmed visibility, `POST_CONFIRMED_MS` in `names.rs`) is a display-only value, not a candidate expiry (§8.3). **Whether to set an expiry for held candidates and results, and when to remove delivered rows, remains undecided.** When it is decided, this section must be updated.

## Alternatives and consequences

- **A channel per intake** would separate history better, but it scatters one project's intake across several. One intake is chosen. Bodies read through the same intake remain in the same model history, and a scope check cannot remove the risk that one guild's content is rephrased in a reply to another. **Communities that cannot disclose to each other are not bundled into one intake.**
- **Automatically notifying the first ~200 scalars** would be one step faster, but the body would enter provider history even without subscribing. Chosen instead: the title plus one explicit read. At setup, the user is told that the title reaches the provider, that read results may remain in history including the fallback target, and that the user IDs of visible posters are shown.
- **Manual role ordering** would save API calls, but drifts from Discord's ordering. Discord's order is used and kept separate from visibility. No common state change is created.
- **Default-off replies** are cautious, but make the user choose automatic replies each time a new place is set up. Following the user's emphasis on autonomy, Phase 2 new settings default both parents and subscribed threads to on. Off stays for connection and discovery, writes to unsubscribed threads stay forbidden, the send budget stays, and per-message approval for places set to off stays.
- **Restrictions on quarantine roles** — zero permissions, no overwrites, removal only for roles the intake itself assigned, and a ban on shared guilds — were all rejected. Instead, the permission boundary is: the user can choose one role per guild, and the agent can do only toggling of that role's membership. The effect of the role on Discord follows the user's choice. Administrative permissions and guild sharing are shown in the GUI as separate icons.
- **How results return (section 7.3).** The adopted option is to use the existing `send` only to reply to a received candidate. The alternatives were:
  (b) a result-only argument form on an existing tool (for example `kind="intake_result"`). This changes `send`'s enum, conditional required arguments, validator, and per-provider schema projection. The receipt, permission, and persistence checks would be the same, so this is ranked second and only the part that fits the existing reply form is used for now.
  Carrying the result in `wait` or `finish` arguments was rejected, because it couples waiting or finishing with reporting a result.
  (c) Automatic inference from the final message, lane completion, or PR merge, or registration from the GUI, was rejected. It cannot determine which candidate was resolved, and it hands the reporting work back to the user.
  (d) A dedicated `intake_report_outcome` tool is easier to separate from parent-child delivery, but adds a tool to the catalogue of every target root, including those without Discord. Option (a) matches the wish not to add tools to roots, so (d) was rejected.
  Under (a) and (d) alike, a target root restored after the update loses the old prefix cache for its first request only, and reuses the new prefix from the next normal turn.
- **No free-text reply path to the intake is opened.** A `send` to a candidate is not a message that reaches the intake; it is a recorded state (`recorded`).
- Verification uses mocks only. This ADR does not claim that the behaviour has been confirmed against real Discord.
