# ADR 0030: Per-role model chains and a pool of routes for the same model

## Status

Accepted (2026-10-12). It makes the fallback order concrete in configuration and at run time. The fallback order is: the current provider
profile first, then the same model with another profile, then an alternative logical model. Session affinity keeps a task
on the same profile, because that is what makes the prompt cache work (moved from the deleted ADR 0004).

Amended by [ADR 0046](0046-development-roles-and-review-rounds.md): for the final review, the Reviewer's model
candidates come from the opposing candidate list in the binding of the Worker under review, not from the Reviewer itself.

Amended on 2026-12-23: the cache contract for a role-chain switch to another provider or model was relaxed (see
"Amendment (2026-12-23): a switch to another model may rebuild the provider request").

Amended on 2026-12-31: how provider save adds models to routes, and route generation from the catalog grouping, were
specified (see "Amendment (2026-12-31): automatic additions and generated routes").

## Context

Routes were lists of candidates (profile, model, reasoning effort), and each role pointed to one route. In practice a
route was almost always a redundant path to the same model, but a route for a different model had to be mixed into the
same list. Names and contents drifted apart. Switching models within one route is not the same as switching among
redundant paths:

| | Redundant path to the same model | Switch to another model |
|---|---|---|
| What it is named after | The model | The role |
| Switch mid-session | Mostly harmless | Changes prompt cache, thinking blocks, context window, and price |
| Reasoning effort | Not a property of the model | Determined by role and model together |

A route referring to another route was considered and rejected, because the dependencies would form an arbitrary graph,
with unclear cycles and precedence.

Operational problems were also recorded. A quota-exhausted subscription returned HTTP 403, which was classified as an
authentication error, and the body that distinguished the two was not kept. A fresh run kept trying the exhausted profile
first. Session affinity existed only in memory and was lost on restart. A compacted session whose compaction was an opaque
blob silently lost its context when moved to another provider.

## Decision

### Two tiers

- **Tier 1: route pool (`routing.routes`).** Only redundant paths to the same model are listed here. A candidate carries a
  profile, a model, and the speed and daybreak attributes. It has no reasoning effort. Speed and price tiers belong to the
  pool entry, because role chains must not switch on cost. A candidate is identified by (profile, resolved model ID, speed,
  daybreak).
- **Tier 2: role chains (`agents.*.models`).** A role lists Tier 1 names in priority order, each with its own reasoning effort.
  A chain can refer only to Tier 1. The depth is always two, so cycles cannot occur.
- Named chains are not created. A chain's name is the role (and category) itself. Switching role sets uses role profiles.
- A role without `models` uses a route with the same name as a single-element chain.
- Configuration schema v3. Migration from v2 rewrites each role's logical model reference into a chain entry carrying the
  effort of the route candidate. It warns when efforts differ among candidates, or when the referenced route is absent from
  the same file.

### The fallback goes around once

- At run time a chain expands into the concatenated candidates of its routes, with pool boundaries.
- On a failure at position i, the router tries i+1 through the end, then wraps to the start and tries up to i-1. When it
  returns to the original position it stops and returns the error. A transient failure (429, 5xx, timeout, transport) gets one
  more attempt at the original position at the end of the lap.
- Each member is tried at most once per lap. A member in cooldown is skipped without sending a request.
- The pool boundary is crossed once every member of the current pool has failed or is in cooldown, regardless of the failure
  kind. Redundancy would be useless if an outage still stopped the work.
- Exception: when the pool is exhausted by a transient failure with a short Retry-After (30 s or less by default), the router
  waits that time once and retries before crossing the boundary. This keeps a short outage from moving a long session to an
  expensive model.
- After a successful member, the pin moves to it and is not moved back. Changing provider or model breaks the prompt cache, so
  it is done rarely. A new session resolves from the head of the chain.

### Error classes and cooldown

- A request failure keeps its error detail, redacted and truncated.
- Classification is per provider type. For subscriptions, an HTTP 403 whose body shows a usage limit is classified as quota,
  not as authentication.
- Cooldown state is kept in the runtime only and is not persisted. Quota stops the whole profile. Rate limiting stops
  (profile, model) only. The period follows Retry-After or the reset time, else the configured default. A generic
  authentication failure stops the whole profile for a fixed 60 seconds; it has no configuration option. A failure recorded
  again starts a new 60 seconds and does not shorten a later existing deadline. A quota-classified 403 is not subject to
  this authentication cooldown.
- Health is per run and is not carried to other runs.

### Pins are persisted

- The pin (position in the chain, profile, concrete model) is saved in the run snapshot and restored into affinity.
- If the pinned target is unusable at restore (in cooldown, or removed from configuration), the restore is treated as a
  switch and goes through the normal fallback.

### Compaction and switching

- The summariser is chosen in this order: the current provider's native compaction, then the running role's chain (members that
  are usable and have a context window larger than the input), then structural summarisation. Structural summarisation uses no
  model and always completes. A dedicated compactor role can replace the chain step.
- Before a switch (fallback or restore), if a checkpoint holds blocks the new target cannot read (for example an opaque compaction
  blob), the checkpoint is replaced by a fresh summary of the original messages it covered. Those originals remain in the run
  context and the snapshot.
- If the history after the switch exceeds the new context window times the threshold, normal compaction runs before sending.
- A switch loses the cache anyway, so compaction at that point adds no extra loss. The cache contract treats a switch as an
  explicit boundary. (Amended 2026-12-23: a switch that keeps the provider and resolved model may keep the cache; see the
  amendment below.)

### Thread model selection takes effect at the next user input

- Saving a model, effort, or role default does not change the selection of a running turn. The next ordinary user input adopts
  it, and if the applied selection differs, the existing switch preparation runs before that first request. Re-specifying the
  same effective model with a different selection is allowed one boundary.
- If the editing interface and the replay of opaque checkpoints are compatible, only the replay reset and a required context fit
  run, and summarising the history again is not required. Incompatible edits follow the existing re-summary conditions.
- This boundary never changes sent history, ToolResults, system, tool schemas, or the cache affinity key beyond the model switch
  itself. Later normal requests keep the new prefix. (Amended 2026-12-23: this now holds only when the applied selection keeps
  the provider and resolved model; a selection of another provider or model follows the amendment below.)
- Saving the selection alone, internal wakeups, Continue, goal submission, and configuration reload are not triggers. Fallback and
  direct preference changes keep their existing rules.
- A restart before the first send keeps the applied selection and the minimal transition evidence in the snapshot. Old provider
  input is verified against the old selection, and the current permission checks are not skipped.

### Automatic grouping of the same model

- When a provider is added or a model enabled, the catalog's canonical model ID is looked up. A pool with the same canonical ID and
  speed class gets an automatic member at the lowest priority. Pools no role references are not created.
- Within one profile, when several enabled models share one canonical ID (for example two context-window variants), nothing is added
  automatically and the user chooses. A canonical ID means the same weights, not necessarily the same window or price.
- The grouping is not recomputed on each config read, because aliases whose contents change would silently change pool membership.
  If the canonical ID changes upstream, only a warning is shown.
- Family names are too coarse for grouping. A model without a canonical ID is not grouped automatically.
- Context window is judged per member, not per pool.

### Speed and daybreak attributes

- Candidates gain `speed` (standard, fast, ultrafast) and `daybreak` (off, blue, red). The `+fast` suffix is removed, and the model
  field carries the provider's real slug. Ultrafast and non-off daybreak are only for the Codex protocol. Fast is only for protocols that
  can send a service tier. Image generation candidates cannot use non-default values.
- Member identity extends to (profile, resolved model ID, speed, daybreak), so the same slug with different attributes is a different
  fallback candidate and pin target. Automatic grouping never merges rows that differ in these attributes.
- A candidate the catalog confirms as unsupported is skipped without sending a request, as a non-transient candidate failure. When the
  catalog information is missing or unknown, the request is sent as configured. This intentionally differs from upstream Codex, which falls
  back to standard.
- A specific Codex access-program refusal on a non-off candidate stops only that member for the run's health lifetime, not the whole profile.
  Rate limits remain per (profile, slug), shared across attributes.
- Migration from `+fast` is manual. The user moves models to real slugs, adds `speed = "fast"` where wanted, checks per-role differences, and
  re-selects saved selections and pins.

### System instructions per model family

- At run start, the family base text and the model preset are chosen from the member actually resolved for the invocation. The preset comes from the
  entry, the binding's family presets, or the bundled default, in that order. An explicit first model choice does not borrow the entry's setting.
- The family and preset text of all candidates is saved in the run with the placement inside the single system message. Routing stays live.
  A prefix-changing choice of family is allowed only where the chain members actually change, at a boundary prepared before the first send.
- Fork inherits the fixed table, not the pin. A run without a fixed table continues without re-selection.
- Those boundaries (next-selection, normal compaction, Responses scope change, tools-only) never re-select the system instructions.

### Idle compaction exception

- Automatic compaction during idle waiting ([config reference](../config/evorch-core.md)) is the one exception to the order above. It summarises with the
  same profile and model as the last successful ordinary request, sending the same request with the final assistant reply and a temporary
  summary instruction appended. The aim is to use the old prefix's cache just before it expires.
- It never uses native compaction, because an opaque blob covering a partial range would duplicate the retained tail. If the model summary fails,
  structural summarisation takes over. An input-caused interruption is not a fallback trigger.
- The result is one history-replacement boundary. The next request creates the prefix of the new checkpoint.

## Rejected alternatives

- A route that refers to another route. The dependency graph would allow cycles and unclear precedence.
- Named chains separate from roles. Role profiles already cover switching role sets.
- Recomputing automatic pool membership on every config read.

## Consequences

- Route names describe the model and role chains describe the purpose, so names no longer drift from contents.
- Reasoning effort is set per role, so the same model can run at different effort for different roles.
- Migration is per file, so the user must check it when route and agent settings are in separate layers.
- The fallback lap and the Retry-After wait lengthen the time before an all-failed error is returned.

## Amendment (2026-12-23): a switch to another model may rebuild the provider request

The user approved a relaxation of the "Role-chain model switch" rule of the AGENTS.md cache gate. It covers fallback and the
switch that applies a user's new thread model selection.

- A switch is a boundary where the provider cache is not expected to survive. For the first request to the new member, the
  runtime may rebuild the provider-facing request as that member needs: System sections, the tool catalog (tools the member
  cannot handle may be omitted), and the projection of history (re-summary/compaction, dropping reasoning or other blocks the
  member cannot use, rendering tool calls/results as text).
- It still keeps the canonical host record, every completed tool outcome (a prior call is never redispatched, and a request of
  unknown outcome is never automatically resent), permissions, and the logical run affinity. Later turns preserve the new prefix.
- Exception: when the new member has the same provider and resolved model as the previous one (only profile, account, reasoning
  effort or generation settings differ), the cache may survive, so the earlier stricter rule still applies to that switch. Any
  required re-summary/compaction is the boundary's single history replacement; only the model-dependent System sections fixed at
  run start (family baseline and model-specific preset) may be re-selected at the first request to the new member; all other
  System content, tools (schemas/order/descriptions), sent history, ToolResults and the cache affinity key stay unchanged,
  except that tools the new member cannot handle may be omitted and any results of those tools included in the history must
  be sent as text. Already-sent reasoning may also be dropped from the replay at that switch (encrypted reasoning cannot be
  replayed to another profile, account or endpoint).
- The rule permits a rebuild; it does not require one. Runtime behaviour does not change with this amendment. The Claude Agent SDK
  host-summary boundaries of [ADR 0048](0048-claude-subscription-agent-sdk.md) are separate and unchanged.

## Amendment (2026-12-31): automatic additions and generated routes

This specifies "Automatic grouping of the same model" (#1989). Both features use the identity (canonical model ID, tier, model
kind), where the tier comes from the model ID, and read only the cached models.dev catalog.

### Additions on provider save

- Only models that the save newly enables trigger an addition. In `default` and every named role profile, each route that some
  role uses, has the same identity and does not yet have this provider gets the model at its end with `auto = true`. The
  candidate must be valid for every role that uses the route. Existing candidates keep their order, attributes and comments.
- Several matching models are judged over all enabled models of the provider: if a match includes a new one, none is added.
- An addition never fails the provider save, and included files are never written. A matching route is skipped with a reason
  when an include owns it, another layer changes it, its TOML form cannot be extended, several models match, it has 32
  candidates, the file or the Routing view would exceed its bound, or an included routing, role profile or agent file changed
  during the save. No atomicity across files is claimed.
- Without a cached catalog the provider is saved and the routes are not checked.
- The GUI notifies the counts and shows the details until dismissed. The report is kept in memory only.

### Generated routes

- Settings → Routing → "Generate from models.dev…" proposes, for one role profile, a route per identity that two or more
  providers serve, named `{canonical}:{tier}` (`:standard` included). Its candidates are not `auto`.
- Nothing is written until the user selects proposals. Only those are appended as new tables after the existing file, whose
  bytes are kept. They may be routes no role uses yet: the rule that such pools are not created applies to automatic changes.
- A group is not offered, and is counted with its reason, when a route already pools it, its name is taken or shared by two
  proposals, a provider has several matching models, a name cannot be shown safely, or it exceeds the candidate or preview
  limit.
- Nothing is added when a selected route was not shown or is selected twice, the configuration or an included routing, role
  profile or agent file changed since the preview, an include owns the role profile, the TOML form cannot take new tables, or
  the result would exceed 256 routes, 128 KiB or the Routing view bound.
