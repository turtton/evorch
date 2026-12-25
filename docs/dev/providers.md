# Provider behavior notes

Notes for developers on how provider requests behave: transient overload recovery, failure
classification and cooldowns, billing checks for subscription accounts, compaction when a run
moves to another model, and OpenAI Chat Completions details. The list of supported providers is in
[Providers](../providers.md).

## Transient overload recovery

Streaming chat requests retry `server_is_overloaded` failures even when Codex
reports them as HTTP 400, including `response.failed` SSE events. The default
policy makes at most three attempts in total: the initial request, a retry after
250 ms, and a final retry after another 500 ms. If overload persists, the failure
includes the attempt count and the last provider error. Cancelling the run also
cancels pending retries.

Other HTTP 400 errors and authentication failures still fail immediately. Rate
limits retain their existing quota handling. Low-level `send` and `stream` calls
do not gain retries; recovery remains in the shared `send_streaming` path.

Responses API streams (Codex and `openai`) begin with HTTP 200, so failures that
arrive as `response.failed` or top-level `error` SSE events are classified by
their code. Both dialects accept the same event shapes: an `error` event may carry
`code`/`message` at the top level or nested under `error` (nested fields win), and
`response.failed` carries them under `response.error`. A `retry-after` entry in
`error.headers` (integer seconds or an HTTP-date, name matched case-insensitively)
is read the same way as the `Retry-After` header of an HTTP 429 response, which
now also accepts an HTTP-date. A delay too large to become a deadline (for
example `u64::MAX` seconds) is ignored, so it never reaches routing's cooldown
arithmetic. Only the Codex `rate_limit_exceeded` and `slow_down` codes carry an
SSE delay into the resulting error; no other code uses it. When a status is
synthesized, the error body keeps the code first: `code: message` when the event
has a message, otherwise just the code.

- `openai`: `server_error` is handled as an HTTP 500 server failure and retried,
  and `rate_limit_exceeded` is handled as a rate limit without a delay. Other
  codes remain HTTP 400 errors.
- Codex follows the classes of Codex CLI 0.166.0:

  | Code | Result |
  |---|---|
  | `rate_limit_exceeded`, `slow_down` | rate limit; the delay comes from `error.headers`, else from a "try again in N s/ms/m" hint in the message |
  | `server_error` | HTTP 500 (retried) |
  | `policy_capacity_unavailable` | HTTP 503 (retried) |
  | `server_is_overloaded` | HTTP 400, retried as described above |
  | `insufficient_quota`, `credit_balance_exhausted`, `organization_spend_limit_exceeded`, `project_spend_limit_exceeded`, `usage_not_included`, `usage_limit_reached` | HTTP 402, which routing treats as a quota failure |
  | `model_not_found` | HTTP 404 |
  | `context_length_exceeded` | HTTP 400; `ProviderError::is_context_window_exceeded()` identifies it (no runtime recovery yet) |
  | `flex_unavailable`, `invalid_prompt`, `cyber_policy`, `bio_policy`, `misalignment_policy_violation`, any unknown code | HTTP 400, not retried |

Semantic difference from Codex CLI: evorch ends the turn at the first failure
event. Codex CLI treats a top-level `error` event as terminal only for
`flex_unavailable` and `model_not_found` and otherwise keeps reading the stream;
evorch treats a top-level `error` with any code as terminal.

A `response.incomplete` with an unknown or missing reason finishes as
`Other`: executable tool calls are removed from the final response and logged
for diagnosis, so the runtime ends in Error without executing them or requesting
a continuation. Partial text, reasoning, and usage are retained. Known reasons
`max_output_tokens` (Length) and `content_filter` (ContentFilter) retain their
existing behavior, including tool execution when tool calls are present.

How each reason ends, next to Codex CLI 0.166.0 (the Responses wire is shared by
`openai` and Codex):

| Reason | evorch | Codex CLI 0.166.0 |
|---|---|---|
| `max_output_tokens` | `Length`; tool calls kept | `ResponseIncomplete` error |
| `content_filter` | `ContentFilter`; tool calls kept, not retried | `ContentFilter` error (retried) |
| `interrupted` | `Other("incomplete: interrupted")`; tool calls dropped, no continuation | completes with `end_turn = false`; the turn continues |
| unknown or missing | `Other("incomplete: <reason>")` / `Other("incomplete")`; tool calls dropped | `ResponseIncomplete` error |

Continuation after `interrupted` and a retry after `content_filter` are not
implemented.

The `usage` of a terminal `response.completed` / `response.incomplete` is
optional (Codex may omit it). A missing `usage` is not reported as zero: no
usage event or cache-reuse observation is recorded for that response, a
`ProviderUsageMissing` diagnostic is emitted once, and `ChatResponse` and
`RequestCompleted` carry `usage_reported = false` so the ledger (no cost), the GUI
(no billing, no latest-context size) and the runtime (estimate for context size,
budgets and the rules injection budget) never read the placeholder zeros as
measurements. Official compaction responses follow the same rule.

## OpenAI Chat Completions tool-result content

A single-text tool result is sent as a string, while a redacted result with its
following notice is sent as ordered text parts. What was and was not checked:

- OpenAI's Chat Completions type definition allows a tool message's `content` to
  be a string or a non-empty array of text content parts
  ([API reference](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)).
  This was confirmed through search results; the original page was not fetched.
- vLLM [issue #39614](https://github.com/vllm-project/vllm/issues/39614) is a
  related report about a model's chat template. It does not show that an
  endpoint rejected array content.
- Not checked: OpenRouter, Groq, DeepSeek, Mistral, Together, Fireworks, Ollama,
  llama.cpp, Gemini-compatible endpoints, xAI, Cerebras, OpenCode and
  Neuralwatt. No live endpoint was tested either.

Revisit this format if an endpoint is confirmed to reject array content.

## Billing and Extra Usage

Extra Usage lets a plan account spend beyond its allowance. evorch cannot read
that setting reliably. Check it on the account's subscription page yourself
and turn it **off**, for each account you set up, and check again when you change
the profile or the account. At run time a launch is refused unless the service
reports that the overflow is off, and a run is stopped, before
anything more is sent for it, as soon as the service reports that overflow is or
may be in use; the error names what was reported and what to check. An ordinary
nearly-used-allowance notice does not stop a run.

## Failures and cooldowns


Each failed request records its failure kind and a short error detail in the
`RequestFailed` event. The detail is redacted (the profile's credential and
any secret-shaped text become `***`) and limited to 1 KiB, so a quota message
remains visible in the transcript and diagnostics after the run ends.

Failures are classified for routing as follows:

| Failure | Kind | Cooldown scope | Duration |
| --- | --- | --- | --- |
| HTTP 402 | quota | whole profile | `Retry-After`, else `quota_secs` |
| Kimi subscription HTTP 403 whose body reports a usage limit | quota | whole profile | `Retry-After`, else `quota_secs` |
| Codex non-`off` Daybreak HTTP 403 / stream 400 with exact code `access_program_not_enabled` *(shape is source-derived and unverified)* | auth | that `(profile, model, speed, daybreak)` member only | lifetime of the run's health (not persisted) |
| Codex `subscription_sharing_usage_limit_exceeded` (HTTP 429 or in the stream) | quota | whole profile | `quota_secs` (the reset time is not inferred) |
| Codex `subscription_sharing_usage_unavailable`, `subscription_sharing_user_unavailable` (HTTP 503) | server, retried a bounded number of times | none | — |
| Codex `subscription_sharing_user_not_eligible`, `subscription_sharing_route_not_supported`, `chatpass_v2_scope_not_authorized`, `chatpass_v2_invalid_authorization_context` (HTTP 403), `subscription_sharing_invalid_user` (HTTP 401) | auth; the sign-in is kept | whole profile | fixed 60 seconds (not configurable) |
| Codex `subscription_sharing_unsupported_capability` (HTTP 400) | other; not retried with the same body | none | — |
| Other HTTP 401 / 403 | auth | whole profile | fixed 60 seconds (not configurable) |
| HTTP 429 / rate-limit response | rate limited | that `(profile, model)` across all attributes | `Retry-After`, else `rate_limit_secs` |
| HTTP 5xx, timeout, other | — | none | — |

Cooldown health is kept per run ID, so a failure skips the affected candidate
only within that run. A Codex (Sign in with ChatGPT) error line reads
`ChatGPT plan: <code> (HTTP <status> | in stream[, param <p>][, request <id>])`;
the usage-limit code adds `ChatGPT plan usage limit reached.` General auth failures ignore `Retry-After` and
`routing.cooldown`; the profile becomes eligible again when the fixed deadline
passes, but expiration does not trigger an automatic retry. If a later request
reaches the profile and fails with auth again, a new 60-second deadline is
recorded from that failure (an existing later deadline is never shortened).
Cooldowns are not carried to other runs, including new and continued runs; a
continued run inherits only the root route pin. Reconfiguring the model resets
health. A `CooldownStarted` event records the target, cause, and duration;
there is no matching end event.

The default periods can be changed under `[routing]`; a role profile's
`routing` table accepts the same keys:

```toml
[routing.cooldown]
quota_secs = 1800      # default: 30 minutes
rate_limit_secs = 30   # default: 30 seconds
```


## Compaction across a switch

Moving a run to another member discards the provider's prompt cache, so the
switch is also where the history is prepared for the new member. Before the
first request is sent there:

- A checkpoint made by official compaction (an opaque Codex blob) is
  re-summarized from raw history when the new member cannot replay it. A Codex
  blob is replayed only to the endpoint and Sign in with ChatGPT account that
  made it; a blob made before the Sign in with ChatGPT update, or for another
  account, is re-summarized once when the run continues. The blob itself is
  never read or forwarded.
- A change of editing interface (`apply_patch` versus `edit` and `write`)
  always summarizes the old history as text, **even without a checkpoint**.
  This includes editing calls after an existing checkpoint, so the next
  agent request never replays the old interface's calls raw. It applies to
  fallback, explicit model changes, and settings reloads that change the
  override for the same profile/model. Each such fallback adds one summary
  invocation (and a model call when using the model summarizer). Same-interface
  fallback does not add this summary, and a first request without earlier
  history does not summarize. See
  [apply_patch](../apply-patch.md#history-and-model-switches).
- The history is compacted when it is above the new member's context window
  × `[compaction].threshold`.

These use the existing `ModelSwitch` compaction boundary before the next agent
request. Later requests preserve and reuse the new prefix; a restored run
whose pinned member is unavailable goes through the same steps. Settings
reloads retain the prior editing interface. If that record is absent after a
restart/resume, an opaque checkpoint triggers a conservative re-summary; with
no checkpoint, only an earlier incompatible `apply_patch`/`edit`/`write`
`ToolUse` triggers one. Incompatible visible editing calls are checked even
when a prior-interface record exists, so a failed re-summary remains a required
boundary on resume. Model-switch checkpoints and compactions derived from them
persist an optional `protects_history` marker: later compaction operates on
the projected history and cannot re-expose the replaced raw calls/results.
Ordinary checkpoints omit this marker and retain their existing serialized
bytes and compaction input.

Summaries use official compaction when the run's member supports it, then the
chain, then the structural summary, which needs no model. Ordinary structural
summaries are lossy; when recovering a protected checkpoint, structural fallback
explicitly retains its readable body verbatim, independently of recent-message
selection. If that body exceeds the summary byte limit or the prepared context
cannot fit the target window, preparation stops without committing the candidate
checkpoint, replay scope/floor, or context-usage baseline. The previous durable
context remains available for retry; hidden raw tool batches are never restored
as a fallback.
A summary skips members whose window cannot hold its input and never moves
the run's pin. Without `agents.roles.compactor` models, the running role's chain
summarizes, from the run's pinned member. With them, an ordinary model summary
is tried on the run's pinned member first; if that fails, on the compactor's
models in order, then on the rest of the running role's chain in its fallback
order from the pin, and only then falls back to the structural summary. Every
candidate is its own request, sent once (the router neither retries it nor falls
back by itself, though a failure still records its cooldown), with its own
summary timeouts, and a timeout, an
empty summary or a cut-off one counts as that candidate's failure. A re-summary
before a model switch, an explicitly chosen model and the idle compaction of a
waiting run are not affected. The compactor is never started as an agent:

```toml
[agents.roles.compactor]
models = [{ route = "claude" }, { route = "moonshotai/kimi-k3" }]
```

Version 2 files are migrated when loaded: `logical_model` becomes a
single-entry `models` list, and a route candidate's `reasoning_effort` moves to
the chain entries that use that route. The first saved change rewrites the file
as version 3.

## Claude API-key reasoning controls

This section covers the Claude API-key backend (`type = "anthropic"`). The Claude Agent SDK backend
reads what the launched Claude Code reports instead (next section).

**Source.** What a model supports comes from the Anthropic Models API
(`GET /v1/models`, the `capabilities.effort` and `capabilities.thinking` groups), never from a
table in this repository. A missing key is "unsupported"; a missing group is "no data" and is named
as such. A dated snapshot or alias supports only what all of its entries support. The list is read
once per composition (by the composition's verification, or by the first request that needs it)
and is neither persisted nor refreshed; only a successful read is kept, so a request that finds it
unread retries. Two concurrent requests read it once.

**Failures are reduced to their kind.** `models_api_error` removes the upstream body, URL and any
credential before the error leaves the provider: an HTTP failure keeps its status and a fixed text,
transport/JSON/request failures a fixed text. A failed verification is retained, as before, until
the composition is replaced (reload or restart); the Claude API-key backend says so
(`model list could not be fetched (…); kept until the next reload: reload to verify again`, or
`model is not advertised by provider (absent from its fetched model list); check the model id, then
reload`). Every other provider, the Claude Agent SDK included, keeps its former text and cut.

**Derivation.** An explicit effort is sent exactly or refused before anything is sent:

- `none` needs `thinking.disabled` and sends `{"type":"disabled"}`;
- a level needs `effort.<level>`. With adaptive thinking it sends
  `{"type":"adaptive","display":"summarized"}` and `output_config.effort`; with only manual budgets
  it sends `{"type":"enabled","budget_tokens":min(B, max_tokens-1)}` (B is 1024 / 4096 / 16384 for
  low / medium / high; `xhigh` and `max` need adaptive thinking; `max_tokens` must exceed 1024);
  with neither it sends `output_config.effort` alone;
- no effort sends no controls, whatever the model supports;
- a temperature other than the default is refused where thinking is on or the model always
  thinks (`disabled` unsupported). `none` keeps the caller's temperature.

**Pin.** The resolved controls are pinned per run in `RunRestoreDescriptor.reasoning_pin` (written
just before an Agent request is sent). While the profile, model and effort are unchanged the pin is
sent unchanged or the request is refused: a reload that changes what the model is said to support
never changes a request mid-run, and a budget that no longer fits `max_tokens` is refused, never
cut. A different model or effort is an explicit boundary and derives again. Auxiliary requests
(compaction, titles, hosted search) neither read nor write the pin. A reload hands the store to the
replacing model; a fork inherits the pin.

**The record.** The descriptor stores one opaque value and never interprets it:
`{"v":1,"pin":…}` or `{"v":1,"blocked":{profile,model,effort}}`; only an absent field is "no
record" (a run saved before pins existed derives as a new run does). A record that is `null`, of an
unknown version, damaged or inconsistent is kept and written back unchanged (the descriptor is
re-serialised by recovery, child renewal and fork seeding), is reported at restore
(`ReasoningPinUnreadable`, with the run), and refuses only that run's explicit effort, once, with
its key then blocked in the record. No other run is affected, and an unspecified effort still
sends. Changing the effort derives again.

**Refusals.** The reason (at most 440 characters) names the model, the effort and the supported
levels (an empty set is `[]`; `none` is listed when supported), and says how to continue. It reaches the
final error, the `PROVIDER_UNAVAILABLE` diagnostic and the parent's `failed:` relay whole: the
profile/model labels give way (`…`), never the reason. A refused candidate gets no request and no
cooldown, and the chain moves on.

**Continuing a refused run.**

| Run | How |
|---|---|
| root | change or remove the thread's effort and continue (same run) |
| delegated child | change the role/category effort, reload, the parent messages the child (same run) |
| final Reviewer (`review_of`) | its models are frozen with its basis: change the Worker's `review_models`, reload, and delegate a new Reviewer with the same `review_of`. A failure without a verdict is not a failed round |
| child with its own `model_preference` | the saved selection outranks role configuration: delegate again with a supported effort |

**Not guaranteed.** An API 400 for a level the Models API lists as supported; downgrades (an older
build reading a newer record); live behaviour (verified with local mocks only).

## Claude Agent SDK reasoning effort

The Claude Agent SDK backend (`type = "anthropic-subscription"` with `backend = "agent-sdk"`) has
no table of what a model supports. It asks the session it launched.

**Source and matching.** The bridge's `ready` frame carries `model_efforts`: at most 64 rows of
`{value, resolved, effort}` built from the SDK's `ModelInfo` (`supportsEffort`,
`supportedEffortLevels`; display names and descriptions are never sent). The host looks the launch
model up by exact `value`, then by exact `resolved` (`resolvedModel`, the wire model an alias
resolves to); several rows are intersected. A model with no row, a row without effort fields or
with an invalid shape, a bridge that sends no report and a malformed report are *no data*, which is
not "unsupported". `[1m]` and dated IDs are different IDs.

**Where it is judged.** Once per launch, at the end of `launch_session` (after the launch is
recorded and owned, before the session is handed over, so before any write to it, any transition
report or any binding change), and for auxiliary sessions (title, `/btw`, hosted search, judging)
after `start_admitted`. It is never judged against a table, a remembered refusal or another run's
report. A live session and a held release launch nothing and are not judged again; the credential
re-check, sign-in and measurements judge nothing. An unspecified effort is never refused: when the
data is unusable the SDK default is left alone and one warning is logged per launch.

**What the synchronous check still does.** `effort_for` keeps only the SDK option's syntax
(`low|medium|high|xhigh|max`; `none` has no option), and `temperature` and the output limit are
checked as before. Those refusals keep their old behaviour (the role chain may fall back from
them).

**What a capability refusal is.** `ProviderError::CapabilityRefused`: the session started and
nothing was written to it. It is not retried, the role chain does not fall back from it, routing
sets no cooldown and it is never an unknown outcome. The launched session is retired and its
records are left as they were. The attempt's `RequestStarted` is not emitted for it (an explicit
effort delays that event until the session is chosen). Texts (at most 420 characters): S1 "not
supported by M (…; selectable: …)", S2 "no usable effort data (reason)", S4 a pair the host knows
the CLI does not carry as asked (`REPORTED_NOT_CARRIED`, empty for Claude Code 2.1.355), all ending
with how to continue; S3 is the synchronous syntax refusal.

**Continuing.** A run that never sent to its SDK session can be continued in place after an effort
refusal. The refusal's own end (an Error snapshot whose history is only the system prompt and the
user inputs) saves `RunRestoreDescriptor.sdk_unsent_first` (`{v, run_id, messages, digest}`); a
continuation of the same run reads it only at the existing "first SDK request unproven" gate and
only when the run is an in-place Error continuation to the SDK with no session record, the record
matches the saved history, and the history holds no answer, ToolResult or compaction. Admission
removes it before the snapshot is reserved. It is written only for an effort refusal of this very
call (the synchronous S3, taken only when the same settings without the effort pass, and the
launch-time refusals S1, S2 and S4); a temperature, output-limit or attribute refusal, a recovery's
first request, a held release, an earlier attempt that may have sent, a request that was sent and
never answered, an older, damaged or mismatching record all fall to the existing
`first_request_unproven`. A delegated child needs no record: change the role's effort, reload, and
the parent messages it.

**Answered sessions.** A session's effort is fixed when it starts. A different effort asked of a
session that answered is refused (`S6-live`) or, after a restart, as a settings change that points
to a new run. Nothing here promises a recovery for it, and a resumed or moved launch whose session
no longer reports the fixed effort is refused without changing the effort.

**Settings screen.** A subscription profile offers the SDK's five levels narrowed by the levels
written for the model (`effort_levels`); the model's own support is judged at launch, so a level may
be offered and then refused. Not guaranteed: a report that says supported while the upstream
answers 400, the organisation's limits, live behaviour (verified with the pinned CLI against local
mocks only; see `sidecars/claude-agent-sdk/GATE.md`).
