# Codex subscription compatibility

The `openai-codex` provider signs in with Sign in with ChatGPT (SIWC) and sends
inference and the model catalog to the fixed base
`providers::CODEX_API_BASE_URL` (`https://api.openai.com/v1`) through the Responses
API over HTTP and SSE. The profile's `base_url` is never a destination; a nonempty,
non-official value only produces a `PROVIDER_CONFIG_IGNORED` warning. Tests replace
the base only through `FactoryOptions.codex_base_url_override`, never through config
or the environment. Tool execution, permissions, schemas, arguments, and stored tool
names remain evorch's contracts; the wire shape follows the Codex CLI where SIWC's
preview limitations allow it.

Items marked *(pending L<n>)* were not confirmed by the live-account check of the
SIWC migration and use the conservative default described until checked. Sign-in,
ID-token verification, the model catalog, both tool shapes, refresh rotation and
revocation were confirmed against a real account.

The reference is the Codex CLI source tag
[`rust-v0.166.0`](https://github.com/openai/codex/tree/rust-v0.166.0); no client
version is advertised on the wire. Paths below are relative to `codex-rs/` in that tag:

| Short | File |
| --- | --- |
| `client.rs` | `core/src/client.rs` (`build_responses_request`) |
| `common.rs` | `codex-api/src/common.rs` (`ResponsesApiRequest`) |
| `metadata.rs` | `core/src/responses_metadata.rs` |

The official OpenAI dialect (`type = "openai"`) shares the conversion code in
`crates/providers/src/wire/responses/` but does **not** follow Codex-specific rules;
every dialect-specific rule lives in `impl ResponsesDialect`.

## Compatibility boundary

### Headers

| Header | Behavior |
| --- | --- |
| `Authorization` | `Bearer <access token>`; matches |
| `originator` | Always `evorch` |
| `User-Agent` | `evorch/<CARGO_PKG_VERSION>` |
| `x-client-request-id` | A fresh UUID for every HTTP request, including a 401 resend |
| `session-id`, `thread-id` | Both carry the run's UUIDv5 (the value of the ordinary turns' `prompt_cache_key`) on every request of a run: inference, compaction, hosted web search and a 401 resend. Hosted web search has no `prompt_cache_key` in its body, so it carries only the headers. In a live comparison on the SIWC endpoint (gpt-6.2-sol and gpt-6.3-astra), cached tokens were read for the ordinary turns only when both headers accompanied the key; the effect on hosted search was not measured. A request that belongs to no run (the catalog) sends neither |
| `chatgpt-account-id`, `version`, `x-openai-internal-codex-responses-lite` | Not sent on inference, compaction, hosted web search, the catalog or a 401 resend; Lite requests are accepted without the internal header. The `client_version` query is not sent either. Only the quota usage request sends `chatgpt-account-id` (see [Usage numbers](#usage-numbers)) |
| `OpenAI-Beta` | Not sent on HTTP, on any path (responses, compaction, hosted web search); matches Codex. Only Codex's WebSocket handshake sends a beta value, and evorch has no WebSocket |
| `Accept`, `Content-Type` | `text/event-stream`, `application/json`; matches |
| `x-codex-*` routing, window, turn-state, and metadata headers | Not sent (difference) |
| `Content-Encoding` | Bodies are not compressed; Codex uses zstd (difference) |

### Request body

Field order follows `ResponsesApiRequest` in `common.rs`:
`model`, `stream`, `service_tier`, `access_programs`, `input`, `tools`,
`tool_choice`, `parallel_tool_calls`, `reasoning`, `store`, `include`,
`prompt_cache_key`, `text`. evorch does not emit `stream_options` or
`client_metadata`.

| Field | Behavior |
| --- | --- |
| `instructions` | **Absent.** Codex has no such field. Concatenated system messages (joined by a blank line) become one developer message at `input[0]`, as in `client.rs`; an empty system text adds no message |
| `input[0]` developer message | `{"type":"message","id":"msg_<uuid>","role":"developer","content":[{"type":"input_text","text":…}]}` |
| developer message ID | `msg_` plus a UUIDv5 of the instruction text under an evorch-fixed namespace. Codex derives the namespace from the thread ID; evorch's text-only ID is the same for equal text across runs and restarts, which keeps the input prefix byte-identical (intentional) |
| `input[0]` for Responses Lite | When the model is Lite and has tools: `{"type":"additional_tools","id":"at_<uuid>","role":"developer","tools":[{"type":"namespace","name":"functions","description":"","tools":[…]}]}`, ahead of the developer message, then the history. The ID is `at_` plus a UUIDv5 of the serialized tools under an evorch-fixed namespace (Codex derives the namespace from the thread ID), so equal tools keep one ID. No item without tools |
| `tools` | For non-Lite models and for models the catalog does not describe: `[{"type":"namespace","name":"functions","description":"","tools":[…]}]` with the function and custom (`apply_patch`) tools sorted by name, or `[]` without tools (SIWC accepts function and custom tools only in a namespace or in `additional_tools`). The ordinary shape sends each schema as it is; `strip_unsupported_keywords` applies to the Lite shape only. **Absent** for Responses Lite models (the tools are in `additional_tools`). The shape is fixed per model by the client's immutable wire snapshot |
| Output `function_call` / `custom_tool_call` | `namespace` absent or `"functions"` is accepted and the tool is matched by `name`; any other namespace is `InvalidSse` and nothing runs. Replayed calls carry no `namespace`; calls and outputs pair by `call_id` |
| `previous_response_id`, system items | Never sent (SIWC preview limitation) |
| `tool_choice`, `store`, `stream` | `"auto"`, `false`, `true`; matches |
| `parallel_tool_calls` | `true`; `false` for Responses Lite models, as Codex |
| `reasoning` | `effort` is the explicit setting, else the model's `default_reasoning_level`, else `medium`. `summary: "auto"` is sent whenever the model accepts the parameter (`supports_reasoning_summary_parameter`, true when the catalog is silent). The catalog's `default_reasoning_summary` (`none` for the Lite models) is ignored on purpose, so evorch keeps requesting summaries (difference). `context: "all_turns"` for Lite models, omitted otherwise |
| `include` | `["reasoning.encrypted_content"]`, on the compaction request too; matches |
| `prompt_cache_key` | For a request that belongs to a run, the UUIDv5 of the run ID in the OID namespace (`Uuid::new_v5(&Uuid::NAMESPACE_OID, run_id)`), identical in every ordinary turn, the compaction call, a 401 resend and hosted web search of that run; unchanged within the run, so it is not a cache boundary. Omitted when there is no run. The key scopes the provider cache to a run: a delegated, forked or rewound run has its own run ID and therefore its own key, so it does not reuse its parent's cache (difference: Codex derives the key from the session, which a fork can inherit) |
| `text` | `verbosity` is the model's `default_verbosity` when the catalog says the model supports verbosity; `format` only for structured output, with evorch's schema name and strict flag (difference). No per-request verbosity setting exists yet |
| `service_tier` | Set by the route candidate's `speed` attribute (`standard` omits the key; `fast` sends `"priority"`; `ultrafast` sends `"ultrafast"`). `standard` is never catalog-checked. Before sending a non-default tier (prior to scope resolution or switch preparation), evorch checks the immutable wire snapshot's `service_tiers[].id`: a completely read list lacking the tier (including `[]`) skips inference HTTP as a non-transient candidate failure and advances fallback (an explicit or exhausted selection fails with a reason); a missing or unreadable list, a partially readable list without a matching id, or an unretrieved/unlisted model sends the requested tier as asked — **an intentional difference from upstream Codex**, which drops unadvertised or unknown tiers back to default (`additional_speed_tiers: ["fast"]` is never wire evidence). The attempt observation records the tier actually sent |
| `access_programs` | Top-level `{"cyber": "<value>"}` set by the route candidate's `daybreak` attribute (`off` omits `access_programs` entirely instead of sending `"standard"`, an intentional difference from upstream Codex's `program_for_turn`; `blue` sends `"daybreak_blue"`; `red` sends `"daybreak_red"`). `off` is never catalog-checked. Before sending `blue` or `red`, evorch checks `available_access_programs.cyber` in the immutable wire snapshot: a completely read nonempty list lacking the value skips inference HTTP and advances fallback; a missing or empty (`[]`) list, or a partial/unreadable list without a matching entry, sends `access_programs` as asked — **an intentional difference from upstream Codex**, which omits the program when metadata is missing or empty. The attempt observation records `access_program` |
| `max_output_tokens`, `temperature` | Never sent for Codex; matches |

### Model catalog and request shape

The model catalog (`GET {base}/models`, which returns `models[]` with `slug`,
`display_name` and `visibility`) decides the request shape per model. Only models
whose `visibility` is `"list"` or absent are offered in pickers and candidates; the
wire capability lookup still covers every model. SIWC returns the same capability
fields as the earlier Codex catalog; a model without them gets the defaults
(ordinary shape). `CodexModelInfo.capabilities`
keeps what the shape needs: `use_responses_lite`, `default_reasoning_level`,
`supported_reasoning_levels`, `supports_reasoning_summary_parameter`,
`support_verbosity`, and `default_verbosity`, while `CodexModelInfo` also tracks
advertised `service_tiers` and `available_access_programs.cyber`, used by the
pre-send attribute checks. Every capability field is optional.
For the advertisement lists, unreadable or partly malformed data does not prove
that an unlisted value is unsupported: a requested value found in the readable
entries is supported, while an absent value in a partial or unreadable list is
unknown and is sent as requested. A completely read `service_tiers` list proves
absence (including `[]`); Daybreak requires a completely read, nonempty
`available_access_programs.cyber` list to prove absence (`[]` is unknown).
`additional_speed_tiers` is not wire evidence. Thus unfamiliar catalog data does
not block requests. The catalog is read
from the same fixed base as `/responses`. The usable context window is `context_window`
or, when that is missing or zero, `max_context_window`.

Catalog HTTP reads share a process-local, non-persistent cache across clients,
compositions, context-window resolution and settings Fetch. Identity is the actual
catalog URL, Sign in with ChatGPT identity, and SHA-256 of the access token
(not the profile name). Nonempty successes expire **five minutes after completion**;
access does not extend TTL. At most 128 completed entries are retained, without stale
fallback or eviction of in-progress flights. Concurrent callers share one flight.
Cancellation/runtime teardown releases ownership so a waiter can drive HTTP on its
own runtime; no runtime-owned HTTP task is kept in the cache.

| Layer | Success | Failure or empty catalog | Recovery |
| --- | --- | --- | --- |
| Shared cache | Retains nonempty results until TTL/capacity eviction | Shares only within the current flight, never retains | Next independent acquisition tries again; no automatic retry/backoff |
| Client discovery (`list_models`) | First nonempty result fixes the wire snapshot only if unset; later listings retain the first nonempty result | Returns the error or `Ok([])` without establishing a wire snapshot | Next listing acquires again |
| Client wire snapshot | Immutable after discovery or first generation/compaction/capability use | First wire use fixes legacy capabilities on failure/empty, with a warning on failure | New client (provider update/reload); later successful discovery cannot change an existing wire snapshot |
| `verify_candidates` | Retains verification per composition | Retains failure per composition, unchanged | Provider update/reload reconstructs composition |

A model missing from the snapshot gets default capabilities. Catalog TTL refresh
is **not** a prompt-cache boundary: an established client never changes request
shape, instructions, tool order, already-sent input or cache affinity. Successful
listing diagnostics remain visible; `catalog_cache_hit=false` means this call
performed HTTP, while reuse and flight join report `true`.

### SSE

| Event | Behavior |
| --- | --- |
| `response.output_text.delta`, `response.output_item.added/done`, function-call argument events | Handled by the shared Responses interpreter |
| `response.reasoning_summary_text.delta` | Handled as a single reasoning delta (no `summary_index`) |
| `response.completed` | `usage` is optional, as in Codex (`null` or an absent key); `response.id` is read for logs only (Codex requires it). See "Missing usage" below |
| `response.incomplete` | Mapped to a finish reason, not an error; `usage` is optional. See "`response.incomplete`" below |
| `response.failed`, top-level `error` | Flattened to evorch's error classes; Codex distinguishes more kinds and a nested `error` frame (difference) |
| Unknown events | Ignored; matches |
| Malformed JSON | An error (stricter than Codex) |

#### Missing usage

When the terminal event carries no usage, evorch finishes the response normally
and does not invent a zero: no usage event is recorded, no cache-reuse
observation is made, and one `ProviderUsageMissing` diagnostic (warning) is
emitted per response; the response id is logged. The response carries
`usage_reported = false` (`ChatResponse`, `CompactionResult`), and the
request-completed event carries the same flag with zero token counts as
placeholders. Downstream, those zeros are never treated as measurements:

- the usage ledger stores the flag (`usage_requests.usage_reported`, and
  `usage_daily.unreported_count` after rollup) and no cost for the request (a
  reported zero keeps `$0`); the Usage tab, in both recorded and current price
  modes, marks a total that contains such requests as a lower bound (`*`), and
  the evaluation report lists the models as "no reported usage" and treats the
  cost as incomplete, for ledger records and events alike;
- the GUI never prices the request as `$0`: the run's live cost is marked partial,
  the request is not shown as the latest context size, and the previous one is
  cleared;
- OTel spans omit `gen_ai.usage.*`;
- the runtime leaves `last_usage` empty, so context sizing uses the serialized
  byte estimate, and charges an estimate (the request as actually sent, with its
  instructions and tool definitions, plus the response) to the run budget, the
  goal usage, summary and official-compaction calls and the rules injection
  budget instead of zero;
- the next request's cache baseline is the last reported request.

The compaction request follows the same rule: its encrypted state is returned and
only the usage record is skipped (the budget is charged an estimate).

#### `response.incomplete`

| `incomplete_details.reason` | Codex 0.166.0 | evorch |
| --- | --- | --- |
| `max_output_tokens` | `ResponseIncomplete` error | Finish reason `Length`; partial output and tool calls kept (difference) |
| `content_filter` | `ContentFilter` error (retried) | Finish reason `ContentFilter`; partial output and tool calls kept, no retry (difference) |
| `interrupted` | Completed with `end_turn = false`, so the turn continues | Finish reason `Other("incomplete: interrupted")`; tool calls dropped, the run ends in an error, no continuation (difference) |
| other or missing | `ResponseIncomplete` error | Finish reason `Other("incomplete: <reason>")` (`Other("incomplete")` when missing); tool calls dropped, the run ends in an error |

Adding continuation for `interrupted` and a retry for `content_filter` is
deliberately out of scope for now.

### Transport and other surfaces

HTTP POST only (Codex prefers WebSocket and falls back to HTTP).

Sign-in is SIWC browser PKCE with dynamic client registration through
`/api/accounts/{authorize,oauth/token,oauth/revoke}`; the device flow is gone. The
redirect is `http://127.0.0.1:{1455|1457}/auth/callback`, and a pasted callback is
accepted only for `127.0.0.1`. The first authorization sends
`client_id=dynamic_agent_client`, `agent_name_hint=evorch`, the host ID
(`codex-agent-host-id` in the user configuration directory), `resource`, PKCE S256,
`state` and `nonce`; reauthorization sends the issued client ID and host ID, plus
`prompt=consent` only when the stored sign-in lacks the plan scope
`chatgpt.tokens.use.direct`. `id_token_hint` and `login_hint` are never sent, and
the ID token is verified (RS256 against the JWKS, `iss`, `aud`, `exp`, `iat`,
`nonce`, `sub`) and then discarded. The stored record holds the issuer, client ID,
subject and optional tokens; a record of the earlier format reads as signed out.
Token exchange, refresh (with `resource`, without `scope`) and revocation use form
bodies. Refresh, terminal-error clearing, sign-in and sign-out of one credential
account run under a cross-process lock
(`<user_config_dir>/locks/codex-<hash>.lock`) and re-read the record before writing;
every request re-reads the store. A store built without a lock directory (a
library user or a test) serializes within its process only. Sign-out revokes and
keeps the registration.

Compaction uses the normal `/responses` path with a trailing `compaction_trigger`,
as Codex does *(pending L6)*. Each compaction block records its origin (dialect,
endpoint fingerprint, account); a blob is replayed only when its origin matches the
request's scope. A blob without an origin (made before the SIWC migration) or from
another account or endpoint is never sent: the runtime re-summarizes it from raw
history once, at the existing replay boundary, without rerunning completed tools or
changing `prompt_cache_key` (`cache_preservation_e2e` E1–E4). Hosted web search
over SIWC is *(pending L7)*.

### Errors

A non-success response's body (up to 64 KiB) and `x-request-id` /
`openai-request-id` are read before the shared conversion. An `error.code` from
the SIWC list becomes `ProviderError::Subscription` with the code, a sanitized
`param` and request ID; the same is built from `response.failed` and `error` stream
events. The raw body is not kept. Its summary reads
`ChatGPT plan: <code> (HTTP <status> | in stream[, param <p>][, request <id>])`,
and the usage-limit code appends `ChatGPT plan usage limit reached.` (no address;
the GUI offers Manage usage only in the Account card and the quota details).
Routing classes are listed in
[Failures and cooldowns](../providers.md#failures-and-cooldowns). Direct-admission
answers before the stream opens (`{"detail": …}` with 401, 403 or 503) carry no
code and keep the status classification; `detail` is not shown.

### Usage numbers

Numeric usage for the footer is outside SIWC, because the usage endpoint does not
answer a SIWC token: it is read from `https://chatgpt.com/backend-api/wham/usage`
with the Codex CLI's access token from `$CODEX_HOME/auth.json` (else
`~/.codex/auth.json`), read only and never refreshed or written, and with
`chatgpt-account-id`, the only request that sends it. The numbers are those of the
account the Codex CLI is signed in to. When they cannot be read the quota is
"unavailable" (stop rule undetermined), which never touches the SIWC sign-in.

## Caching

The developer message sits at the head of `input`, so it is part of the cached
prefix. Its ID and text depend only on the instruction text, hence a run's later
requests, requests after compaction, and a restarted run all begin with the same
bytes. Changing the instruction text changes the ID and invalidates the cache,
which is the same behavior as any other instruction change.

The cache contract (`mock_openai::cache_contract`) accepts a Codex request with or
without a top-level `instructions` string. It compares the developer message like
every other `input` item: unchanged across ordinary turns, and unchanged across a
verified compaction boundary.

For Responses Lite models the `additional_tools` item is the first `input` item and
the developer message the second, so both are part of the cached prefix. The tools are
the sorted, serialized tool set, so the item is byte-identical on every request while
the tool set is unchanged, across compaction boundaries and after a 401 resend. The
cache contract accepts `additional_tools` as an ordinary leading item (id prefix `at_`,
developer role, nonempty tool objects) and still rejects a change to it after the first
request.

The official-compaction call (`compaction_trigger`) is built like Codex's
(`compact_remote_v2_attempt.rs` sets the base instructions on the prompt and
`client.rs` puts them at the head of `input`): evorch passes the window's system
messages, the same ones an ordinary generation request carries, separately from the
history being compacted. The compaction request therefore has no `instructions` and
begins with the identical developer message (ID and text) followed by the compacted
history, with the same tools and settings, `include` and `prompt_cache_key` included.
Only the history is replaced, at the one verified boundary.

## Verification record: service tiers, access programs and the 403 denial

This section records the ChatGPT Codex backend that evorch used before the SIWC
migration (`chatgpt.com/backend-api/codex`, `client_version=0.166.0`); none of it
was repeated against `api.openai.com/v1` *(pending L10)*. It records what was
checked, against which version, and what was not. It
documents the evidence and limits for the per-candidate speed and Daybreak wire
behavior and the 403 handling built on it. Status words: **source** (read in the
named tag), **observed** (seen in a real backend answer for that `client_version`),
**unverified**.

Versions. Before the SIWC migration evorch sent `client_version=0.166.0` and followed tag `rust-v0.166.0`. An
earlier study observed a catalog for `client_version=0.171.0` (source then read at
`openai/codex@494c43b0c53d946a7e9ea7226116413fa5b74af5`). That is a different version.
For 0.166.0 one catalog and one refused request were observed on 2026-12-01 (see
"Observed for 0.166.0" below); no other item below has a 0.166.0 backend answer. Both
full trees `rust-v0.166.0` and `rust-v0.171.0` were read for this record. The bundled
catalog `crates/providers/fixtures/codex/models_catalog_0166.json` is the `models.json`
shipped in the CLI, not a backend response.

| Item | 0.166.0 | 0.171.0 | evorch |
| --- | --- | --- | --- |
| Catalog entry `service_tiers: [{id, name, description}]` | source: `protocol/src/openai_models.rs` `ModelServiceTier`, `ModelInfo::supports_service_tier` | source: same shape (`ModelServiceTier` identical) | read per entry; a list that was read completely and lacks an id is "unsupported", a missing or unreadable list is "unknown"; an empty or blank id is no advertisement, so it leaves an absent id "unknown" |
| `priority` tier wire value | source: `protocol/src/config_types.rs` `ServiceTier::Fast.request_value()` is `"priority"` | source: same | sent as `service_tier: "priority"` (unchanged) |
| `ultrafast` tier | source: only a string, gated by the `UltrafastMode` feature in `core/src/config/mod.rs`; no enum | source: also dropped to the default tier when the catalog does not list it (`core/src/session/model_catalog_settings.rs`) | read from the catalog like `priority`; sent as `service_tier: "ultrafast"` when `speed = "ultrafast"` (skipped before inference HTTP if the completely read list lacks `"ultrafast"`, sent as asked if unknown) |
| Request field | source: `codex-api/src/common.rs` `ResponsesApiRequest.access_programs`, serialized as `{"cyber": "<value>"}` (`AccessPrograms`); values `standard`, `daybreak_blue`, `daybreak_red` in `protocol/src/turn_input.rs` | source: same field; the request struct also gains `prompt_cache_options` and `request_country`, which evorch does not send | sent as `{"cyber": "daybreak_blue" \| "daybreak_red"}` when `daybreak` is `blue` / `red` |
| ChatGPT-auth requests forward the program | source: `core/src/cyber_access_program.rs` `for_auth`, called from `core/src/client.rs` | source: same | client-side evidence only, not proof that the backend accepts it |
| Catalog `available_access_programs.cyber` | source: `protocol/src/openai_models/access_programs.rs`; values this client does not know are dropped while reading, so a list of only unknown values reads as empty | source: same, plus a saved-choice helper | read per program; a list of only unknown values is a complete list without the program; an empty or blank entry is no advertisement, so it leaves an absent program "unknown" |
| Program choice when Daybreak is off | source: `tui/src/daybreak.rs` `program_for_turn` sends `standard` when the model advertises it, nothing when the list is missing or empty | source: file identical | difference kept on purpose: nothing is sent for off (`access_programs` omitted entirely) |
| Account availability | source: `tui/src/daybreak.rs` `availability` (any advertisement is available; empty catalog is unknown; every model with a nonempty list and no advertisement is "not available") | source: identical | the same rule, per program (Blue and Red apart), over the whole catalog before hiding or cutting |
| Missing or empty metadata | source: Codex sends neither tier nor program | source: same | intentional difference: when support for a requested tier or program is unknown, evorch sends it as asked rather than dropping to default; a complete catalog that explicitly lacks the requested value still rules out the candidate |
| Catalog values for the account | observed on 2026-12-01 (below) | observed for 0.171.0 only, in the earlier study (not repeated) | the ACCOUNT card reads whatever the backend returns and shows "Unknown" when it says nothing |

#### Observed for 0.166.0

Observed on 2026-12-01 against the subscription backend with `client_version=0.166.0`, one
ChatGPT-auth profile (`codex-personal`), one catalog `GET` and one Responses `POST`. The raw
record holds no secret and is not committed.

| What | Observed |
| --- | --- |
| `/models` `available_access_programs` | Every model (13 of 13) has both `cyber` and `daybreak_availability`. `daybreak_availability` is `available` or `unavailable_for_model`. `cyber` lists `standard`, `daybreak_blue` or both. No model advertises `daybreak_red`. evorch ignores `daybreak_availability` and reads Blue and Red from `cyber` only. |
| `gpt-6-luna` with `access_programs: {"cyber": "daybreak_red"}` | HTTP 200, and the SSE stream has one `error` event: `{type: invalid_request_error, code: invalid_access_program, param: access_programs.cyber}`. This is not the 403 `access_program_not_enabled` below. evorch's stream conversion turns it into an internal HTTP 400 and drops `param`. |
| A real HTTP 403 `access_program_not_enabled` | Not observed. |

### The 403 `access_program_not_enabled` denial

| Question | Result |
| --- | --- |
| Does 0.166.0 recognise the code? | **No.** Nothing under `codex-rs` handles `access_program_not_enabled`; an HTTP 403 ends as `CodexErr::UnexpectedStatus` (`codex-api/src/api_bridge.rs`). The one mention is the app-server test `app-server/tests/suite/v2/cyber_access_program.rs` (API-key session): status 403, body `{"error":{"type":"invalid_request_error","code":"access_program_not_enabled","message":…}}`. |
| Does 0.171.0 recognise it? | **Yes**, in two shapes. HTTP: status 403 and a code read from the body at `/detail/code` or `/error/code` (the first found), else from the decoded `x-error-json` response header (`codex-api/src/api_bridge.rs`). Stream: an `error` or `response.failed` event whose code is `access_program_not_enabled` (`codex-api/src/error.rs`, test in `codex-api/src/sse/responses_error_tests.rs`). The 403 test `core/tests/suite/websocket_fallback.rs` uses the body `{"detail":{"code":"access_program_not_enabled"}}` and expects no further retry. |
| Observed at the subscription backend? | **Unverified in every version.** No real denial with this code was captured; the shapes above come from client source and its tests. The 0.166.0 request observed on 2026-12-01 was refused in a different shape (HTTP 200, stream `invalid_access_program`; see "Observed for 0.166.0"). |
| What reaches evorch | `ProviderError::Http { status, body }` carries status and body text only (response headers dropped by `http.rs` `map_response_error`), and a stream failure is flattened (`wire/responses/sse/failure.rs`) to `Http { status: 400, body: "<code>: <message>" }`. On HTTP 403, `CodexClient::send_response` inspects `/detail/code`, `/error/code`, and the base64-decoded `x-error-json` header (`error.code`), normalizing an exact `access_program_not_enabled` match to `access_program_not_enabled: the requested access program is not enabled` while leaving other 403 bodies unchanged. If code fields conflict and the remaining body could be misread downstream as an access-program denial, evorch prefixes an explanation of the conflict. Stream `response.failed` / `error` events remain flattened to HTTP 400 with `code: message` |
| What evorch's code extraction reads | `error.code`, top-level `code`, or `code: message` (`error.rs` `body_error_code_is`), with `detail.code` and `x-error-json` handled by the Codex HTTP normalization above. `ProviderError::is_access_program_not_enabled` checks exact code `access_program_not_enabled` on HTTP 403 and stream-flattened HTTP 400 (including `RetriesExhausted.last`); substring matches are ignored. Routing (`is_access_program_denial`) separates this from general profile `Auth` only for non-`off` Codex candidates and stops only that `(profile, model, speed, daybreak)` `MemberKey` for the run's health lifetime |

All four 403/stream shapes (`error.code`, `detail.code`, `x-error-json`, and
`response.failed`) remain **source-derived from `rust-v0.171.0` and unverified
against the real subscription backend**. The mock fixtures test how evorch
classifies those shapes and isolates only the denied non-`off` `MemberKey` (while
general 403s, near-miss codes, `off` candidates, and 401s continue to trigger
profile-wide `Auth` cooldowns); they are not evidence of production backend
behavior until a real denial is captured.

## Intentional differences

- Client identification (`originator`, `User-Agent`) is evorch's own.
- Equal developer instruction text gets the same message ID in every thread.
- `prompt_cache_key` is derived per run, not per Codex session, so a fork or rewind
  starts a new key.
- Malformed SSE JSON is an error rather than being skipped.

- Reasoning summaries are requested for every model that accepts the parameter, even
  when the catalog's default summary is `none`.
- `additional_tools` and developer message IDs do not depend on the thread.

Other differences listed above are known gaps, not design choices.
