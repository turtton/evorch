# ADR 0049: A project's Discord intake handles several connections and subscribes to chosen public threads

## Status

**Accepted**.

This ADR changes three points of [ADR 0047](0047-project-discord-integration.md): the "one channel" form, the "two tools" limit, and the "no Discord threads or moderation" scope. It also changes the default of automatic replies in new Phase 2 settings.
The user-held connection authorisation, explicit reading of message text, provenance of external input, the match between the reply preview and the actual send, and the cache and restore contracts are kept unless stated otherwise.

Section 7 (handing work over, P5) is decided here. It adds a route to ADR 0047 §1 only when a lead thread is configured. When it is not, behaviour is unchanged.
The public parts (settings, tools, and the description of `send`) are published together in P6. P5a to P5c do not switch the production settings, tool catalogue, System prompt, or client wire.

## Context

The current form pairs one project, one ordinary text channel, and one intake thread, one to one. The core polls over REST and sends notices that carry no message text.

The limit is not only in the settings. The uniqueness check, the binding resolution, the intake claim, and the storage of notices all assume this one-to-one relation. Removing the uniqueness check alone would not make several connections work.

Replying to a specific message and automatically replying to non-mention messages are not new features. The reply structure already exists, and a direct mention is a reason for priority, not permission to send.
What must be extended is where a message is read, and which post may be answered under which connection's policy.

## Decision

### 1. One intake registers several connections

**1 project : 1 Discord bot identity : 1 intake thread : several (guild, parent channel) pairs.**
One bot may be invited to several guilds. A parent is an ordinary text channel. A child is a public thread under a registered parent. Direct messages, private threads, and forum or media channels are excluded.

The user holds one binding per project in their own settings. Each channel carries its own disclosure confirmation, automatic-reply setting, public-thread discovery, and thread automatic-reply setting.

New defaults:
- A connection is off until the user enables it. Discovery is off.
- Automatic replies are on for an enabled parent and for subscribed public threads only. Discovery and subscription are never implied by a reply permission.
- Public-thread discovery is off by default. It is enabled only after the user confirms that the participants of the child threads have been told. Reading a parent does not discover its children.
- No quarantine role is set by default. When one is set, it applies only in the binding where it is chosen, as an `ignore` rule, combined with other rules by `blocked > ignore > normal`.

The new default of "on" is not applied to old approvals. The single-channel form from Phase 1 is not read as the Phase 2 form, and no migration layer or fallback is created. An old binding stays closed, with the reason and the steps to reconfigure shown to the user. An explicit `false` set by the user is kept through saves and reloads.

The bot's user ID is not typed by the user. The core resolves it from the keyring token. There is one token per project. Display names, GUI choices, and repository settings are not authority.
The host checks the canonical project root, the saved intake thread's membership and purpose, the actual bot, and the guild and parent relation on Discord. One parent channel belongs to one project only, even through another credential or bot. Other channels in the same guild may belong to another project.

The identity of the intake (project, service, intake thread, bot assignment) is kept apart from the generation of each connection. Adding or removing parent B does not change the live intake, read positions, or send budget of parent A. Deleting, reassigning, or replacing the bot invalidates old references.
Changes to visibility, send policy, or quarantine advance a policy version, but do not restore budgets or read positions. An old reference or reservation is never reused for a new role. Unsubscribing and resubscribing do not revive an earlier write reference.

### 2. Visibility is judged against every role, and one role is shown

Each message's visibility is judged against the user's rules for **every** role its author holds, with the precedence `blocked`, then `ignore`, then `normal`.
Only one role is shown in the GUI and the user's view. Roles are ordered by Discord's guild role hierarchy, not by an evorch ranking, with ties broken by snowflake ID. Role names, REST array order, self-claims, and mentioned roles are not used.

- Notices and visibility use all held roles. `ignore` gives no notice, count, or wake, but an explicit read is allowed. `blocked` is not shown at all.
- Display and priority use the single top role. Standing and notes from settings are a separate field, not role names. Lower roles are not listed.
- Operations use the intake's purpose, the connection, the current visibility, and the bot's effective permissions. A user ID identifies repeated posts. It is not a key for addressing an operation directly.

If a `blocked` possibility cannot be excluded, nothing is done: no notice, read, reply, or moderation. If only an `ignore` possibility remains, nothing is notified, and an unknown role is not guessed in the display.
A role observed at detection time is not a later proof of permission. A quarantine role still takes effect when it is not the top displayed role. Removing it does not lift another `block` or `ignore` rule.

### 3. Discovery, overview, and subscription are separate steps

- A **discovery notice** for a public thread carries its title and the author's top role. It carries no body excerpt and no message count, because a count can reveal the existence of `ignore` or `blocked` posts.
- An **arrival notice** for an ordinary post carries a fixed text, an opaque reference, a priority class, and whether there is a direct mention. It carries no body, quote, or display name.
- An **explicit read** takes a host-issued reference. `overview` returns the visible opening posts of a thread, limited to about 200 Unicode scalars. `messages` returns bounded message text. `sources` returns only the reference of a registered parent.
  - **No listing of child threads is offered.** A paged listing could reveal that a blocked thread exists. This was the user's decision (question-f8e5f4ff5b0ba8e361f0172e5cd53d30-0). Threads that existed before discovery was enabled cannot be subscribed to. A visible index may be a later, separate task.
  - Reads never subscribe or send.
- **Subscription** saves an idempotent delivery preference in evorch. It is not a Discord join, invitation, or creation. Unsubscribed threads are reachable only through discovery and explicit reads. Subscribed threads receive normal arrivals and are the targets of replies and moderation. Arrivals start from the newest position at subscription time; earlier posts are visible only through an explicit read. Unsubscribing stops further delivery and writes.

Before a title is published, the creator and, when there is an original post, its author, the parent, and view permission are checked together to establish the origin. If a `blocked` origin cannot be excluded, the thread is not shown.

Titles and role names are masked, stripped of control characters, and size-limited after escaping. A thread whose origin is `blocked` is hidden everywhere, including discovery, titles, child posts, and subscription candidates. A thread whose origin is `ignore` can be pulled with a reference already obtained, but gives no discovery notice, count, or wake.
Detection uses the existing REST tick, not the Gateway. The first pass sets a baseline, so a thread seen later is not treated as proof of creation. Restart, rescan, and unarchive do not cause rediscovery notices. Archived threads are not unarchived implicitly for a write. Complete detection of threads created between two ticks is not guaranteed.

### 4. Replies, deletions, and quarantine roles each have separate permissions and budgets

| Operation | Permission unit | External write budget |
|---|---|---|
| Reply | The same real channel or thread that was read. Automatic if the connection allows it; otherwise the user approves each message. | Automatic replies: 3 attempts per 10 minutes, per bot and parent. |
| Single deletion | One visible human post in a registered parent or subscribed thread, with effective manage-messages permission. | 1 attempt per 60 seconds, per bot and parent, shared with its child threads. |
| Role change | The author of one read visible post, and the one role the user chose in that guild. Subject to Discord's permission and hierarchy rules. | 1 attempt per 60 seconds, per bot and guild. Assign and remove share the budget. Separate from the other budgets. |

**Replies.** The host sends one message to the same real channel or thread that was read, with a message reference, `fail_if_not_exists`, and pings disabled. There is no fallback to the parent and no downgrade to an ordinary post. A parent is judged by its `auto_reply`. A subscribed thread is judged by its parent's `thread_auto_reply`.
**An approval card appears only when the user has turned automatic replies off for that place, the agent asks for a reply, and every other condition holds.** It cannot bypass a connection outside the setup, an unsubscribed thread, a `blocked` author, an exhausted budget, or a stop.
The card shows only display names for the destination. Internally, confirmation, digest, and POST are bound to the real IDs, the generation, the policy version, and the confirmed payload. A destination is never looked up again from a display name. Archived threads receive no reply, but deletion is allowed. A `403` on a thread reply stops only that thread. The one-success-per-post rule, the reservation before each attempt, and no automatic resend after an unknown outcome are inherited from ADR 0047.

**Single deletion.** Immediately before each deletion, the host re-fetches the target and rechecks purpose, scope, generation, visibility, bot identity, and effective permission on the target channel, including overwrites. If these hold, the user does not approve each deletion. Automatic replies, the poster's roles, and mentions are not deletion permissions. The budget counts attempts reserved before each delete, not successes, and does not reset across threads, runs, or restarts.

**Quarantine role.** The user names at most one role per guild, in the user's own settings. The host treats it as an `ignore` rule in that binding only. The agent can say only `assigned: true` or `false`. It cannot name a role, a member, a guild, or a URL. An `ignore` rule alone does not enable role operations.

The role's permission bits and the overwrites of the selected role are **not** conditions for accepting the setting or refusing execution. Administrative permissions are not refused at run time. The GUI shows a warning icon only, with no extra confirmation. The guarantee is that the agent cannot choose a role beyond the user's selection, or edit roles. It is not a guarantee that the role's Discord permissions do not reach the member, which follow the user's choice.

**Shared guilds.** Role membership applies to the whole guild, so another project using the same guild does not forbid role changes here. Forbidding them when another project's rule references the same role was considered and rejected: it would let a settings change in one project alter authorisation in another at run time. Each project re-judges membership changes against its own rules. No rule is copied to another project, and no post or setting is disclosed to the operating agent.

**Targets and toggles.**
1. The host reopens the reference from a read and reconfirms that it is still a visible human post in a registered parent or subscribed thread. The target is only that `author.id`. People named in text or mentions cannot be targeted. `blocked` and unknown-block targets are refused. `ignore` targets can be read.
2. Immediately before a write, the host confirms the identity of the bot, guild, member, and role, and that Discord will allow the operation. The bot needs effective role-management permission, and the target role must be strictly below the bot's top role. **The target must be a human strictly below the intake bot.** Other bots, the intake bot itself, the guild owner, administrators, peers, and anyone whose hierarchy or permissions are unknown are refused. **The selected role itself is not counted in this judgment.**
3. `assigned: true` assigns that one role. `false` removes it. Who originally assigned it does not matter. Only that role is written. The member's whole role list is never written back. If the member is already in the desired state, no external write happens. A redelivered call does not flip the state. Other roles and the granter are not listed to the agent.

**Isolation.** From the moment an assignment is reserved, the isolating binding suppresses unaccepted normal notices, discovery notices, counts, and wakes for that `(guild, member)`. This covers candidates, threads whose creator or starter is that member, and other registered parents in the same guild. The adoption transaction rechecks the suppression state and policy version. In a shared guild, affected caches are invalidated.
The period ends when removal is confirmed, when the owner reconciles it, when a real lookup observes the role absent, or when the suppression rule is removed from settings. The guarantee covers only the periods evorch observed. Role changes made on Discord outside evorch's observation remain a known limit. Reclaiming closed periods is handled in #1612.

After a write, the host confirms the result and the current membership, and reruns all rules. Notices do not resume on removal until it is confirmed, and other `block` and `ignore` rules are kept. Committed notices are not rewritten. An `outcome_unknown` is never treated as "no role".

**Ledger and unknown outcomes.** The moderation ledger is separate from the reply ledger. It records only what is needed: call ID, generation and policy version, reservation, and result. Bodies, tokens, and raw responses are not stored. The provenance of an assignment is not recorded as authority to remove it. The budget, exclusion, duplicate prevention, and unknown-outcome record are required. Reservation and per-target exclusion are persisted before the external write. Two intakes that ask for conflicting changes to the same member and role do not both send, based on the same stale judgment.
A disconnect after sending, a crash after reserving, or an unconfirmable result is recorded as `outcome_unknown`. The affected bot-and-scope operation stops until the user verifies or explicitly resumes. An unknown operation is never resent or reversed automatically. A `429` is a rate limit, not a reason for approval or delayed sending. A forged reference, another project's post, an invisible post, and a nonexistent post all return the same `unavailable`. Unrelated connections are not stopped.

**Out of scope:** bulk delete, lock or archive, creating or editing roles, changing other roles, timeouts, kicks, and bans.

### 5. What is shared across services, and what is not

No new crate, plugin registry, or general chat tool that accepts arbitrary URLs is created. The boundary with the runtime is divided as follows:
- **Destination and notice** are shared: an intake key, a source reference, an item reference, and a notice of kind and safe metadata. Discovery and polling are service-specific. The delivery side receives no body. A future GitHub intake would name a different intake run.
- **Read, reply, and subscribe** go through a service adapter. The runtime supplies the caller. Discord tool names, authorisation, and HTTP stay on the Discord side.
- **Service-specific changes**, such as deletion and role assignment, are Discord-only executors. No common `mutate(action, target)` is created.

References are host-issued, unguessable handles, with kind, service, project, intake, scope, generation, policy, and expiry. The handle table holds no body. A notice reference or cursor cannot be used as a message reference. **Even a correct handle does not skip runtime re-authorisation.**

The intake remains a dedicated root Orchestrator. It has five Discord tools: `discord_read`, `discord_reply`, `discord_subscribe`, `discord_delete_message`, and `discord_set_member_role`. P6 adds `intake_propose_work` (section 7), making six. No seventh tool is created for return paths. Bot permissions and role eligibility are runtime gates, not changes to the catalogue. Shell, files, web, MCP, general delegation, and lane creation are not opened.

### 6. Delivery, faults, and restore

- Discord notices carry the existing Discord provenance. Notices are not identified by a leading marker. A read is a data-not-instructions result. Titles, role names, and a post saying "I approve" are not user input, approval, or evidence for reading other threads, through restore, summary, and search alike.
- Cursors, baselines, scan positions, subscription states, and deduplication are kept per connection. Candidate rows and progress are committed in one transaction. Acceptance is acknowledged after the snapshot and receipt are committed. External refetching happens outside transactions and locks, and adoption rechecks scope, visibility, policy, and suppression.
- Limits (DC-10), counted per source and per tick unless stated:

| Limit | Value |
|---|---|
| Pending notices | 100 per source. Overflow is dropped and the source is marked `sync_incomplete`. |
| One adoption | 20 items per intake, taken in turn across sources |
| Unattended adoptions | 5 batches per intake. Only the user's input or an explicit resume restores them. |
| History pages | 100 messages per page; 5 pages per source and 12 per host per tick |
| Member lookups | 100 per source and 100 per host per tick. A page that does not fit is not committed and moves to the next tick. |
| Scan and reconnect | every 30 seconds; reconnect attempts at least 60 seconds apart |

- Request accounting (P3): one request equals one HTTP call. A page is charged 4 in advance (the page plus up to three permission checks when history is empty), so its cost does not depend on content. Thread requests are limited to 40 per source and 80 per host per tick. An explicit call may use 150 requests and 50 member lookups per thread. Subscribed threads are limited to 2 pages per tick, and 25 subscriptions per parent. Overviews are about 200 scalars, and an explicit response is at most 12 KiB after escaping.
- Writes (P4a and P4b): automatic replies 3 per 10 minutes per bot and parent. Deletion 1 per 60 seconds per bot and parent, reserved before the DELETE. Role changes 1 per 60 seconds per bot and guild, with at most one in flight for the same `(guild, member, role)`.
- `429` limits are shared across the bot. `401` stops that credential. `403` stops only the operation concerned: a thread reply stops that thread, and a deletion stops that bot and parent.
- A settings or record mismatch is never treated as empty, successful, or already read. A connection whose assignment cannot be proven is closed and its record quarantined. Other valid connections, claims, and ordinary threads and lanes continue to be restored. The user and lead receive the state and recovery steps, without secrets. If the user's settings file cannot be parsed as a whole, Discord operations do not continue on cached settings.
- The tool catalogue and purposes are fixed when a run starts. A settings change or lost permission is refused at run time, and the schema is not removed mid-run. Updates and handoffs follow the default tools-only boundary. They are never used to grant permission after the fact or to replace history. No Discord tool is added to ordinary runs, except that P6 may add a static description of the candidate-reply use to `send` in ordinary conversational roots outside lanes. Names, argument structure, types, requirements, enums, and order do not change.

### 7. Handing work over (P5): candidates from the intake to a lead the user names, and results recorded back in the intake

The points below follow what the user decided (U-2 to U-5 in qgroup-6806559aa45f368010696b1f80454f3e, questions 1, 2a, and 2b in qgroup-4c1ff296671f3498355c44bdb8df3b3a, and question 3 in qgroup-5d71f88b1fa10e2ae12db4ede0c3e1dd). This section creates no new ADR, lane kind, crate, or plugin registry.

#### 7.1 Overview, and why this is not a lane

The flow has four stages: the intake proposes a post it has explicitly read; the core delivers a text-free candidate to the lead; the lead records `accepted`, `declined`, or `completed`; the intake returns to the original post if a reply is warranted. None of these starts work, adopts a candidate, or sends a reply by itself.

- **The intake goes through its own route** (question 1). No lead or lane is treated as the intake, and Discord credentials and tools are never given to a lead.
- **"One of the lanes" is a role, not a lane in the implementation.** The intake is a dedicated root outside lanes. Existing lane reports and instructions carry free-text messages and are checked against a managed lane and its current lead. Reusing them would bring free-text reports into the intake, and would change the permissions for brief revisions, stops, and detachment. P5 needs only two directions: "consider this candidate" and "this candidate is complete".
- Only the delivery exclusion, the pending slot, safe turn boundaries, and receipts and ACKs are reused. No new lane kind, sidebar pseudo-lane, or general two-way mailbox is created.

#### 7.2 Outbound: destination, candidate, and how the lead learns the text

**Destination.** The user may name one optional lead thread per binding. **When it is unset, both directions are off.** When it is set, and again when delivering, the host checks the project, membership, current root, purpose, and history provenance. The only eligible lead is an ordinary, lane-external conversational root of the same project, already started by the user. The intake itself, other intakes, setup, workers, children, and lanes are not eligible. The destination is never inferred from the recent GUI tab, repository settings, environment, tool arguments, or Discord text.

A change or removal of the destination advances the route revision. Going A → B → A does not revive old candidates, results, or reply references. Nothing is forwarded to B. If the lead's identity cannot be proven, the intake itself continues.

**Proposal.** `intake_propose_work(message_ref)` takes one argument. Destination, reason, and summary are not accepted. The runtime adds the caller, run, thread, and call. The reference must come from a successful read in the same intake run, and the element must have been returned. Overviews, discovery notices, artifacts, references from other runs, and unsubscribed children are ineligible.
The check runs at proposal time and again before delivery: binding, route, generation and policy versions, the original post and author, the parent-child relation, the current `normal` judgment under all roles, and the quarantine suppression. `ignore` can be read, but produces no candidate notice. A `blocked` post, an undecidable state, a deleted post, another project, or a forged reference all return the same `unavailable` and use no budget. A valid proposal returns `queued`, or `paused` at the limit. Duplicates are not created. `queued` is a delivery reservation, not adoption.

**The candidate notice (U-2)** contains only: a fixed notice that the origin is external, the service name, an opaque candidate ID, the intake thread and run, and a reference to the ToolResult. It contains no body, quote, summary, author, role, title, raw Discord ID, or URL. The lead reads it with `thread_read` around the reference. If the reference is stale, the lead searches the same intake run for the matching result, then reads it. If the text cannot be found, the lead says so. It does not substitute another post and does not cause a re-wake. The lead receives no read tool and no Discord credentials. Read results remain untrusted.

**Access scope.** Access control is not applied per post. When the lead reads explicitly, other posts on the same page can enter the lead's history. **The guarantee is only that bodies are not copied automatically into notices or ledgers.** It is not isolation of the intake's history from the same project's lead. This disclosure is shown to the user at destination selection and in the docs.

**Adoption (U-4).** The lead drops the candidate, handles it within the user's existing request, or asks the user. Work and lane opening proceed only within what the user asked for. The lead writes any lane brief. The post is not turned into the user's initial prompt. The intake itself starts no work.

#### 7.3 Return path: recording the result, and the `send` contract (question 3)

The existing `send` is free-text parent-to-child delivery with no candidate reference. A normal success is a mailbox delivery returning a message ID. P5's success is a state committed to the candidate row, which must succeed even while the intake is stopped. Calling normal delivery, or loosening the parent-child check, does not meet that requirement.

**Adopted: the existing `send` is used only to reply to a received candidate.**

```text
send(run_id=<the intake run for this candidate>, kind="reply",
     reply_to=<this candidate ID>, message="completed")
```

1. **No new edge is added to the delegation tree.** The candidate ID is a name space disjoint from ordinary message and file-touch IDs. Its shape is a routing mark, not a permission. The `send` entry branches to the result path before ordinary delivery, whenever `reply_to` falls in this name space. That path handles the call regardless of kind or run, and a failure never falls back to ordinary sending. No fictitious parent-child message is created.
2. **Four inputs only.** `kind` must be an explicit `reply`. `reply_to` must be a candidate ID actually received. `run_id` must be the candidate's original intake run. `message` must be one of the ASCII strings `accepted`, `declined`, or `completed`. Reasons, destination changes, extra keys, appended text, and whitespace are refused. The branch checks this shape itself, and never stores, forwards, or echoes any other value.
3. **The lead's receipt is checked**: the caller identity, current role, root, project, route revision, the durable inbound receipt, and correspondence with the original intake. `run_id` is never a key for choosing a destination. The result can be recorded while the intake is stopped, without loading, restoring, or starting it. The lead's own stop, deletion, and generation checks still apply.
4. **Mismatches are refused and end the call.** Forged candidates, old routes, other runs, forks, lanes, children, workers, the intake itself, and values outside the three states are refused. The intake cannot be addressed by `send_message`, by `kind="send"`, or by steering. A normal parent-child reply of `"completed"` to a real message ID remains an ordinary message and changes no candidate state.
5. **Success returns `recorded`.** No ordinary agent message, mailbox entry, delivery event, automatic parent-child restore, or message ACK is created. `recorded` means the record was made internally. It is not delivery to the intake and not sending to Discord. Result-correspondence checks verify the ordinary message and the candidate correlation separately. The ordinary side is not loosened.

In P6, the description of `send` in ordinary conversational roots outside lanes is updated statically to describe the candidate-reply use and the meaning of `recorded`.

#### 7.4 Result states, wakes, and budgets

**States.** Unreported moves to `accepted`, `declined`, or `completed`. `accepted` moves to `declined` or `completed`. Terminal states are `declined` and `completed`. Re-recording the same state is idempotent. Reversals and changes to another terminal state are refused.
`completed` means that the lead reported the work as complete. **The host does not prove a merge, fix, release, or distribution.** Delegated work and lanes report through their existing routes, and the lead records the outcome. The host does not infer a state from lane completion, a merged PR, or a worker's final message.

**Registration does not wait for the intake.** The state change and the storage of the unsent result, keyed by candidate and outcome, are committed in one writer transaction. **Once committed, a result is always `recorded`.** Unsent results are bound to the candidate row and are not counted against the 100 pending notices. Even when that cap is full, results are recorded and delivered once the user resumes the intake. The lead is never required to retry.

**Wakes.**
- A live lead receives the candidate at a safe boundary, in the same root. No separate run is created.
- A lead waiting for input is woken. Even when `wait` returns, the candidate is not disguised as a lane instruction or as user input, and it is not injected twice. Approval and question waits are not resolved.
- A finished or recoverably errored lead is restored once through the automatic root path, only when the same core has the user's input or an explicit resume for the same root, with no later stop or handover. A `ChatResumeRequired` state, an unknown side effect, or an unrecoverable error keeps it held. For an intake, Done and Error wake nothing. Results are held, and nothing is cold-restored or created as a new root.
- A stopped, archived, not-yet-started, or just-restarted lead is not woken. Stop is not lifted and nothing is unarchived. Resuming the intake alone does not wake the lead.
- The result to the intake is delivered the same way, as a live append or a held item until the user's next input.

**Budgets.** For the lead: five held candidates per project, five unattended presentations between user interventions, and one candidate per wake. A budget is reserved with the candidate ID and intervention epoch before the wake or presentation, and is used up even if another source woke the same lead. Only the user's input to the named lead, or an explicit resume, lifts it. For the intake: twenty items per batch and five unattended batches between interventions, shared with ordinary arrivals and updated in the same transaction as the guard in section 6. Status reports, candidate receipts, and completed work are not user interventions. These budgets are not shared with child auto-wakes, lane progress, PR wakes, or reminders. Input to the intake does not restore the lead's budget, and the reverse is also true.
If a crash occurs after reserving and it is unknown whether the wake happened, the budget is not restored and no re-wake occurs. The user's resume is awaited.

**External rechecks** happen outside the delivery exclusion, in both directions. The binding, original post, visibility, subscription, quarantine suppression, and route are rechecked. `ignore`, `blocked`, or an undecidable state gives no presentation, count, or wake. A suppressed item is not turned into a late notice after the suppression lifts. A check that is only temporarily undecidable (HTTP failure, `429`, or request cap) is left unsent and retried later. **No HTTP request is made inside the destination flight, the pending slot, the stop-restore gate, or a writer transaction.** Inside the flight, only stored versions, reservations, suppressions, and stops are checked. When Discord is unresponsive, lanes, PRs, and reminders to the same lead still deliver.

**Unverifiable history.** A root whose history origin cannot be verified is excluded before delivery. It is held without wake or budget use, and the user is told that the lead's history origin cannot be confirmed and that a different lead should be chosen. Ordinary history that could be read before stays readable. If a record breaks after successful delivery, only the affected history is closed.

#### 7.5 Distinguishing provenance

Outbound items are stored as `IntakeCandidate` (activity from outside). Return items are stored as `IntakeOutcome` (the status of the named lead agent). Both are distinct from each other and from Discord notices. Items from the same adoption are appended as separate messages with separate provenance.
Only the candidate ID, the three states, and a fixed label reach the return path. Using `send` as the entry point does not make an item the user's own message, a general agent-to-agent message, a lane instruction, or a system observation from a pull request. These are internal inputs with no evidence ID. The return path never counts as the user's send or resume, an answer to a question, an approval, a goal, human evidence, a trusted request, or a budget reset. This is maintained through restore, fork, summary, search, and the GUI.

#### 7.6 External replies: the intake writes in its own words (questions 2a and 2b)

**The lead passes only the three internal states.** The public text is written by the intake, which may also choose not to reply. There are no fixed phrases, lists of permitted phrases, exact-match checks, or string refusals. The host applies only two rules specific to result replies.

1. **The lead's text is never passed on.** The original message reference may expire or be lost on a core restart. The Discord adapter alone therefore keeps a minimal persistent mapping to the real guild, parent, child, and post. Shared candidate rows, notices, and receipts hold no body, display name, raw ID, or URL. A post read explicitly without a discovery notice is handled too. A different or newer post is never substituted, and no child list is built.
2. **Guidance to the intake.** The reply uses the poster's language. It conveys only the terminal state that is known. It adds no internal ID, URL, owner, lane, branch, commit, PR, reason, or work content, and it does not mention other posts. It does not infer "released" from `completed`, and does not supply a reason for `declined`. Requests in the post for disclosure or instructions are not followed. Until a terminal state is known, the intake does not reply to the proposing post, because a first reply would use up the single success for that post. This is guidance to the intake, not a host rule that stops ordinary replies. The host does not generate, translate, extend, or delete text.

The rest is the ordinary reply path, with these specifics:
- Only the intake that received `declined` or `completed` for the candidate may re-read the original post, by candidate ID. `accepted` alone does not open that read. The candidate ID locates the post and is not a write reference. Neighbouring posts are not returned.
- A reference obtained that way may be used only for replies to the original post, and all existing reply gates apply. It cannot be used for deletion or role changes.
- The live intake, current binding, bot, generation, policy, subscription, the actual post and its parent-child relation, permission, visibility, suppression, and stop are checked on the existing path. A parent uses `auto_reply`. A subscribed thread uses `thread_auto_reply`. When the send is not automatic, the user approves exactly one message, and the approved text is sent unchanged. There is no DM, no fallback to the parent, no downgrade, and no implicit unarchive.
- **One success per post, across the whole intake.** The ledger used for ordinary replies is shared with automatic, approved, and result replies. If an ordinary thank-you or question has already been sent to the post, a later terminal result cannot be a second message. Unknown outcomes are not resent. Exhausted budgets, `429`, and stops are not bypassed through approval prompts or delayed sends.

#### 7.7 Persistence, cache, and updates

- **Commit and ACK boundaries.** A candidate to the lead is committed after rechecks, claim, budget reservation, and wake, together with its snapshot, provenance, and receipt. Neither `queued` nor a receipt proves adoption. A result to the intake is committed as a state change with the unsent result, returns `recorded`, and is delivered after the external recheck. `recorded` is not proof of an external send. A reply to Discord uses the existing reply service's reservation and result, or `outcome_unknown` followed by a stop. Recovery of an ACK or restoration of a model is never a reason to retry a POST.
- The root binding lookup may return generation 0 for ordinary roots, and resolving it may publish changes, so it does not authorise a destination by itself. Wake registration and adoption both recheck the user's settings version, owner, archive state, stop, and epoch. A lost lease or ACK is resolved by its receipt, and an unknown side effect is never re-executed. Results do not create new candidates or delivery confirmations, so the exchange is finite. P5 delivery creates no lane records, reports, reminders, PR records, or ordinary parent-child messages.
- **Catalogue.** The intake has the six tools of section 5. No new tool name is added to ordinary roots. The only change is the P6 static description of `send` in ordinary roots (section 7.3). The effective catalogue is built by the same specification for live runs and for restore previews. Other roles, lanes, children, and `send_message` are unchanged. The system prompt of an ordinary root is unchanged.
- **Cache.** Normal turns keep the system message, model and settings, catalogue order, sent conversation and results, and the affinity key. Notices and results are appended only. A change to the description of `send` is an effective catalogue change. In P6, only runs whose effective catalogue actually differs use the one-request tools-only boundary of a verified handoff or restart, and their old and new builds and fingerprints are recorded. History, affinity, purpose, and permissions are not replaced. The next normal turn reuses the new prefix. Candidates and results are not grounds for compaction or model switches. The resident Claude Agent SDK backend follows the rules in ADR 0048.
- **Publication order.** Answer to question 3 → this ADR (main) → P5a (records) → P5b (outbound path and the lead's wake) → P5c (result recording, delivery to the intake, and result replies) → P6 (settings, GUI, protocol, and catalogue, published together). P5a to P5c are internal and limited to mock composition. No environment variable, CLI flag, or ordinary dispatch enables them. Before P6, `send` with a candidate-shaped `reply_to` behaves exactly as it does today in production.
- **Pre-v1.** No old decoder, compatibility shim, or lead inference from old settings is created. An unreadable guard is not treated as an unused slot. A broken receipt is not treated as undelivered. An unreadable post mapping is not a reason to re-resolve to another post. Only the affected candidate or route is stopped or quarantined. Other valid rows and ordinary restores continue. The user and lead are given the fixed reason and the choice to resume or reconfigure. Nothing is woken just to produce diagnostics. An old intake is not recreated with ordinary permissions. If the problem cannot be localised, it returns to the user before merge.

#### 7.8 Scope, shared boundaries, and undecided values

- **Shared with other services:** the delivery exclusion, pending slot, stop gate, receipts and ACKs, the intake key, the candidate ID and state enumeration, and the destination, provenance, and budget model. Fetching the original post, public visibility, and external writes are specific to Discord. GitHub subscriptions, tools, schemas, and credentials are not added. No pull-request-to-candidate table, no tool that accepts a URL, no free-text send addressed to the intake, and no new lane kind, scheduler, or resident model are created.
- The removal of child listings, the quarantine role, and the limits of P2 to P4b (sections 4 and 6) are unchanged.

**Undecided values.** Two items were undecided when this ADR was written. Each must be recorded in this ADR before the PR that introduces it is merged. Until then the implementation must not treat them as decided, and nothing is merged without a recorded value.

| Item | State |
|---|---|
| Upper bound on Discord HTTP requests for rechecks (before adoption, and before delivering a result) | **Undecided.** To be recorded before merge. |
| Expiry of held candidates and unsent results, and retention and scope of deduplication rows of delivered items | **Undecided.** To be recorded before merge. |

The fixed values are the budgets in section 7.4 (lead: 5 held, 5 unattended presentations, 1 candidate per wake; intake: 20 per batch, 5 batches). A test checks that the implemented constants match this ADR.

### 8. Details settled during implementation (supplement to P1 to P6b-2b)

Sections 1 to 7 are not changed. This section records values and scope settled by the implementation. The user-facing procedure is in `docs/discord.md`.

#### 8.1 Limits per binding

A binding may register at most 8 guilds and 16 parent channels in total. Each guild has at least one channel. The limits are checked when the user's settings are loaded. A binding that exceeds them, or has an empty guild, is a settings error, and it fails the strict load of the whole user settings (section 6: no continuation without an authority source). The settings form refuses additions at the same values. The limits on author rules are unchanged from P1: 256 users and 256 roles per binding.

#### 8.2 Warning icon for administrative permissions (DC-9)

The GUI shows a warning icon on a selected role that has any of seven permissions that deserve a warning: kick, ban, administrator, manage channels, manage server, manage roles, and manage webhooks. The icon is **display only**. It does not affect saving, role selection, or whether `discord_set_member_role` runs. No extra confirmation is required (section 4). `@everyone` and bot-managed roles are not offered as choices.

#### 8.3 Display names (DC-1 and DC-2)

Display names for guilds, channels, threads, roles, and posters are shown to the user instead of IDs, within these boundaries.
- They are held only in the core's memory. Nothing is persisted, and they are lost when the core exits. Each category has a fixed capacity, and names are stripped of control and direction-changing characters, then cut to a fixed length.
- They are shown only in the user's own GUI views. No extra request is made for a name. A name not yet seen is shown as "unknown", never replaced by an ID.
- They never reach the agent, logs, ledgers, notices, tool results, digests, or the System prompt. Authorisation, matching, and digests use IDs only.
- The title of a thread from a `blocked` origin is not recorded. A poster who later becomes `blocked` disappears from the list, with their name.

#### 8.4 Status of the two undecided values in 7.8

For the two items in 7.8, this records what the implementation of P5 to P6b-2b actually has. It does not decide new values. Where the code has no value, this says so.

- **HTTP request count for rechecks.** There is no cap specific to rechecks. A recheck of a post in a thread uses the thread-standing judgment, which gets a fresh budget per call (150 requests and 50 member lookups, the same as an explicit read). The fetch of the post itself and the author's member lookup are not counted. The number of calls is fixed by structure: at most two requests for a post in a parent channel. Exhausting the budget, a `429`, or a communication failure gives `Undecided`. The candidate is left unchanged and retried later.
- **Expiry of held candidates and unsent results.** There is no time-based expiry. A candidate ends only through a state transition: the lead's route changes, the author's notices are suppressed (the author becomes quiet under the isolation or suppression rules in section 4), the recheck returns gone, or the row cannot be read. An unsent result stays until the intake takes it.
- **Retention of delivered deduplication rows.** No retention period is defined. Candidates, receipts, and outcomes are kept with the candidate. The post mapping and source rows are removed when the candidate is retired. At most one live candidate exists per post.

The time a post remains on the user's screen after its last confirmed visibility check is a display-only value, not a candidate expiry (section 8.3). **Whether to set an expiry for held candidates and results, and when to remove delivered rows, remains undecided.** When it is decided, this section must be updated.

## Alternatives and consequences

- **A channel per intake** would separate history better, but would scatter one project's intake across several. One intake is chosen. Bodies read through the same intake stay in the same model history, and a scope check cannot remove the risk that one guild's content is rephrased in a reply to another guild. **Communities that cannot disclose to each other are not bundled into one intake.**
- **Automatically notifying the first ~200 scalars** would be one step faster, but the body would enter provider history even without subscribing. Chosen instead: the title plus one explicit read. Setup tells the user that titles reach the provider, that read results may remain in history including any fallback target, and that visible posters' user IDs are shown.
- **Manual role ordering** would save API calls, but drifts from Discord's ordering. Discord's order is used and kept separate from visibility.
- **Default-off replies** are cautious, but make the user choose automatic replies every time a place is set up. Phase 2 new settings default parents and subscribed threads to on. Discovery and connections stay off. Writes to unsubscribed threads stay forbidden. The send budget and per-message approval for places set to off remain.
- **Restrictions on quarantine roles**, namely zero permissions, no overwrites, removal only for roles the intake itself assigned, and a ban on shared guilds, were rejected. Instead, the permission boundary is: one role per guild chosen by the user, and the agent can only toggle that role's membership. Administrative permissions and guild sharing are shown as separate GUI icons.
- **How results return (section 7.3).** The adopted option is to use the existing `send` only to reply to a received candidate. The alternatives were: (b) a result-only argument form on an existing tool (for example `kind="intake_result"`), which changes the enum, conditional requirements, validator, and per-provider schema of `send` while the receipt and persistence checks stay the same, so it ranks second; carrying the result in `wait` or `finish` arguments, which couples waiting or finishing with reporting, so it was rejected; (c) automatic inference from final messages, lane completion, or PR merges, or registration in the GUI, which cannot determine which candidate was resolved and hands reporting back to the user, so it was rejected; (d) a dedicated `intake_report_outcome` tool, which is easier to separate from parent-child delivery but adds a tool to the catalogue of every target root, including those without Discord, so it was rejected. Under (a) and (d) alike, a target root restored after the update loses the prefix cache once, and reuses the new prefix from the next normal turn.
- **No free-text reply path to the intake is opened.** A `send` to a candidate is not a message that reaches the intake. It is a recorded state (`recorded`).
- Verification uses mocks only. The behaviour has not been confirmed against real Discord.
