# Claude and Cursor providers

For Codex (Sign in with ChatGPT), see
[Codex (Sign in with ChatGPT)](#codex-sign-in-with-chatgpt). For OpenAI API image
generation and editing, see [Image generation](image-generation.md). Only `openai`
exposes this optional capability; it uses a separate image-model chain, not chat tools.

Open **Provider settings** to add a Claude API, Claude subscription, or Cursor
profile. It opens the **Providers** tab of the settings window; see
[The settings window](#the-settings-window). Claude API keys can be read from an environment variable or saved in
the credential store. Subscription profiles support browser sign-in; Cursor also
supports a user API key. Use **Refresh
models** after signing in, select the models to enable, choose a default, and
save the profile. Routing settings can then select the profile.

A Claude subscription profile runs on the Agent SDK by default and you sign it in
from the settings (**Add** › Claude subscription › **Sign in**); see
[Claude subscription on the Agent SDK](#claude-subscription-on-the-agent-sdk-the-default-for-new-runs).
The browser sign-in below is for profiles whose new runs use the native client
(`backend = { type = "native" }`), which is deprecated and not for new setups.

Claude subscription sign-in uses a local callback. If the browser cannot reach
this machine, paste the final redirect URL or authorization code into the login
dialog. Cursor browser sign-in waits for the browser authorization to finish.

For Cursor token authentication, choose **API key**, create a **user API key** at
[Cursor Dashboard → API Keys](https://cursor.com/dashboard/api), paste it into
**Cursor API key**, and click **Authenticate with API key**. This uses your Cursor
plan, not an OpenAI or Anthropic API account. evorch exchanges the key for a native
agent access token and re-exchanges it automatically when that token expires.
The key and access token are kept together in the credential store; the masked
input is cleared when login starts, is cancelled, or the editor closes. Existing
browser credentials continue using OAuth refresh. Model discovery, chat, and
quota requests use the exchanged access token, never the API key directly.
See Cursor's [CLI authentication](https://cursor.com/docs/cli/reference/authentication)
and [documented token exchange](https://cursor.com/docs/rollouts#send-deployment-events).

The footer displays each subscription's remaining quota, with reset information
on hover. Claude shows the five-hour and weekly windows advertised by the
account, plus extra usage charges when enabled. Cursor displays its separate
Cursor Models and Other Models pools, on-demand usage when available, and legacy
request counters when the newer summary is unavailable. Missing limits remain
unknown. A failed refresh keeps
the previous snapshot marked stale and does not interrupt chat.

Claude API keys do not provide the Claude Pro/Max subscription quota endpoint.
The normal request usage and cost views remain available for API-key profiles.

Claude subscription requests use OMP's custom-tool prefix: `read`, `write`,
`edit`, `grep`, and `shell` appear as `_read`, `_write`, `_edit`, `_grep`, and
`_shell`. Other evorch tools use `_mcp__evorch__<name>` with their original
schemas. Argument names and descriptions retain the actual host behavior.
These names are a
provider presentation convention; execution stays in evorch. Names that cannot
fit Anthropic's tool-name constraints use a deterministic hashed MCP name.
Responses and saved tool-call history are translated at the provider boundary,
so internal names, execution, and approval checks use the original tools.
Claude API-key profiles retain their original tool names and argument schemas.

Tools from [external MCP servers](mcp.md) are named `mcp__<server>__<tool>`, or
`mcp_h__<base64url SHA-256>` when the server ID or tool name has characters
outside `A-Za-z0-9_-`, the name would exceed 64 characters, or two tools would
collide (the name is never sanitized). Claude API-key profiles send these names
unchanged. Claude subscription requests wrap them in the same provider prefix as
other custom tools, so the wire names are `_mcp__evorch__mcp__<server>__<tool>`
and `_mcp__evorch__mcp_h__<hash>`. This is separate from the
`_mcp__evorch_h__<sha256 hex>` hash namespace above, which only the provider
layer uses for evorch's own tools whose names do not fit. The provider prefix is
removed from responses and saved history before execution; evorch then resolves
the external name through its server/tool binding table and never parses it. The
`_mcp__evorch__` and `mcp__<server>__` prefixes are therefore different things:
the first is a presentation prefix, the second is the evorch-internal name of an
external tool.

The subscription transport uses a pinned Claude Code compatibility profile for
headers, identity, billing checksums, and one-hour cache markers. See
[Claude compatibility maintenance](dev/claude-compatibility.md) for the reference
versions, validation, and differences from OMP.

Transient overload recovery and other compatibility and verification notes are in
[Claude and Cursor providers: compatibility and verification](dev/providers.md).

## Configuration

Only credential references are written to TOML; OAuth token families and Cursor
API key credentials are stored in the credential store and renewed automatically.
Cursor uses the same configuration below for either authentication method.

```toml
version = 3

[providers.claude-api]
type = "anthropic"
base_url = "https://api.anthropic.com/v1"
api_key_env = "ANTHROPIC_API_KEY"
models = ["claude-sonnet-4-6"]
default_model = "claude-sonnet-4-6"

[providers.claude]
type = "anthropic-subscription"
base_url = "https://api.anthropic.com/v1"
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-4-6"]
default_model = "claude-sonnet-4-6"

[providers.cursor]
type = "cursor"
api_protocol = "cursor-agent"
base_url = "https://api2.cursor.sh"
credential = { type = "keyring", service = "evorch", account = "cursor" }
models = ["default"]
default_model = "default"
```

Use the authenticated model list to find the IDs available to your account.
Cursor's Auto wire ID is `default`. If the account's model list does not
advertise it, select an available model and set it as the profile default.
Cursor uses its native Connect agent transport; tool requests are handed to
evorch's runtime for execution.
Choose Cursor's thinking, effort, and fast variants from the refreshed model
list; the selected variant determines these settings. The chat model picker
therefore offers no separate effort step for Cursor.

Cursor usage is priced as an API equivalent (Cursor is a subscription).
Suffixes such as `-high`, `-fast` and `-thinking` are stripped from the model
ID, and the model family (`claude-*` → anthropic, `gpt-*`/`o*` → openai,
`gemini-*` → google, `grok-*` → xai) selects the models.dev entry whose prices
and limits are used. Cursor's own models (Composer, Grok 4.5/4.6/4.7) use the
rates published on [Models & Pricing](https://cursor.com/docs/models-and-pricing),
including the `-fast` lane; Cursor's documented context windows apply too.
Prices set on a model entry in the TOML take precedence, and the provider
settings show where each limit and price came from.

Claude supports text and tool calls, and preserves signed thinking returned by
the provider across tool continuations and saved history. Subscription profiles
support model-validated reasoning effort, including adaptive thinking on
Sonnet 4.6 and Opus 4.6/4.7; unsupported model/effort combinations fail before
inference. Agent Roles and the chat model picker offer the effort levels
supported by the selected subscription model. Models that require thinking
do not offer `none`, and unrecognized models have no effort selector.

API-key profiles (`type = "anthropic"`) send the same `thinking` and
`output_config.effort` mapping when a route or the model picker selects a
reasoning effort and the model supports it (the capability table is shared with
subscription profiles; Claude Code's `context_management` beta is not sent, so
no `anthropic-beta` header is needed). Nothing is sent when no effort is
selected, so default behavior is unchanged, and an effort the model does not
support (or an unrecognized model ID, such as a gateway alias) is omitted with
a warning instead of failing the request. Enabled thinking requires the default
temperature, so a custom `temperature` with a thinking effort is rejected
before inference.

Prompt cache: within a run, keep the model and effort fixed. Anthropic renders
the resolved effort and thinking configuration into the cached prefix, so
changing the effort between requests is an explicit cache boundary: the cache
restarts on the first request after the change, and continuations that keep the
new effort reuse it again. `cache_prefix_contract` and `claude_cache_e2e` pin
this contract. Switching efforts mid-run is not a history replacement.
Cursor does not expose
temperature, output-token limits, or service-tier controls.

The protocol implementation was informed by
[oh-my-pi](https://github.com/can1357/oh-my-pi/tree/1263bcd83293946b445e0561fc49a464366f0ead),
including its OAuth, native Cursor transport, and quota parsers. Offline mock
tests verify authentication, token rotation, tool continuations, and prompt
prefix preservation. Unknown top-level protobuf server fields are skipped for
forward compatibility, matching the reference client; a valid `turnEnded` is
still required, and unknown fields never authorize local tool execution.
Live account acceptance requires an actual account.

### OpenAI API

An `openai` profile calls the OpenAI Responses API (`POST /v1/responses`) with
the API key as a Bearer token. The shortest form names only the key's
environment variable:

```toml
version = 3

[providers.openai]
type = "openai"
api_key_env = "OPENAI_API_KEY"
```

Omitted fields default to `api_protocol = "openai-responses"`,
`base_url = "https://api.openai.com/v1"`, the `OPENAI_API_KEY` environment
variable, and evorch's built-in OpenAI model list and default model; any field
you set takes precedence. The key can instead be saved in the credential store
with `credential = { type = "keyring", service = "evorch", account = "..." }`.
A `base_url` without `/v1` has it appended, so `https://host` and
`https://host/v1` both send to `https://host/v1/responses`. Other
`api_protocol` values are rejected; use `openai-compatible` for Chat
Completions endpoints.

#### Video input

A run on `gpt-6.3-astra` through an `openai` profile can look at video files.
The model asks for the video with the ordinary `read` tool (`.mp4`, `.m4v`,
`.mov`, `.webm` and `.mkv`) and then reads its metadata and frames with the
client-executed `video_read` tool that evorch declares to it. Only the `openai`
provider type (the Responses API) offers this; Codex (`openai-codex`), Chat
Completions endpoints, the Claude backends, every other model and benchmark
runs do not. In an ordinary run that is not offered it, a `read` of a video file
by the model is refused with a reason.

Frames are cut by `ffprobe` and `ffmpeg` 6.1 or newer inside the run's own
sandbox, so both must be on the `PATH` the sandbox sees (a per-user profile,
`/usr/bin` or a Nix store path; not the system profile `/run/current-system/sw/bin`
and not `~/.nix-profile`). Without them the video tools answer that video
processing is unavailable and nothing else changes.

When a run moves to a member that cannot read video (a fallback, or you pick
another model for the thread), the declaration is dropped for that request and
the earlier video calls and results in the history are sent as text, with the
video reference of `read` turned into a note. This is the one boundary where the
request prefix changes, so the provider cache restarts on the new member; the
next ordinary turn reuses the new prefix. Moving back to a video-capable member
restores the declaration and the native items. The saved history is never
rewritten.

If the model produces a video call that the run cannot accept (video reading was
not offered for that request, no video had been read in the run yet, or the call
is malformed or reuses a call ID), the response is not added to the history, no
tool runs and the turn ends in an error whose reason starts with `video_read:`.
Nothing is lost: send a new message or continue the run (`continue_goal`,
`resume_chat`, or a message from the parent for a child run) and the run goes on
from the same history.

A run that started before this feature and already holds an ordinary call under
one of the reserved video names (`openai.video_metadata_call`,
`openai.video_read_call`) is never offered video reading, on any member, so that
what it sends does not change across an update. Such a run keeps working as
before, only without video. The reason is recorded once per core start in the
core log (target `runtime::video::unavailable_history`, run ID included), and
`thread_read` with `view=messages` shows `"video_read": "not offered: ..."` for
the run to a lead that may read it. Start a new run to read video.

### Codex (Sign in with ChatGPT)

An `openai-codex` profile uses your ChatGPT plan through Sign in with ChatGPT.
Add **Codex** in the Providers tab, **Save** it, then press **Continue with
ChatGPT** in its Account card. In the browser, sign in, choose the workspace,
and allow evorch to use your ChatGPT plan. The browser returns to a callback on
`127.0.0.1` on the machine that runs the core; when the browser runs elsewhere,
paste the final callback URL (it starts with `http://127.0.0.1`) into the box
under the login link. There is no authorization code to paste.

- **After updating evorch**, sign in again with **Continue with ChatGPT**; the
  earlier Codex sign-in reads "Not signed in".
- Inference and the model list always go to `https://api.openai.com/v1`. A
  `base_url` in the profile is ignored, and a `PROVIDER_CONFIG_IGNORED` warning
  says so in the log; the settings window shows no address for Codex.
- A signed-in profile's Account card shows "Using ChatGPT plan · Manage usage";
  the link opens [ChatGPT usage settings](https://chatgpt.com/settings/usage).
- The footer's usage numbers come from the Codex CLI's own login
  (`$CODEX_HOME/auth.json`, else `~/.codex/auth.json`, read only) through an
  unofficial endpoint outside Sign in with ChatGPT, so they belong to the account
  the Codex CLI is signed in to. Without them the footer says "Usage numbers
  unavailable", a quota-used stop rule says "Can't judge" and stops no new run,
  and the quota details link Manage usage; this never affects the sign-in.
- When the plan's usage limit is reached, the request fails as `quota` and the
  transcript's error line carries the code
  `subscription_sharing_usage_limit_exceeded`; see
  [Failures and cooldowns](#failures-and-cooldowns). Manage usage is offered only
  in the profile's Account card and in the quota details.
- **Sign out** revokes evorch's access and keeps the registration, so a later
  **Continue with ChatGPT** signs in again. When the revocation cannot be
  confirmed, the Account card says so; you can disconnect evorch in your
  ChatGPT settings.
- Image generation is not available with Codex. A configuration whose
  `agents.roles.image_generator` chain has a Codex candidate is rejected; move
  that candidate to an `openai` profile or remove it from the route.
- Profiles that name the same credential account share one sign-in. Token
  refresh and sign-out of an account are serialized across evorch processes by
  a lock file under the user configuration directory
  (`locks/codex-<hash>.lock`).

Wire details are in [Codex compatibility](dev/codex-compatibility.md).

### Responses encrypted reasoning replay

Normal `openai` and `openai-codex` requests explicitly include
`reasoning.encrypted_content` and use `store: false`. Confirmed opaque reasoning
items are distinct from displayable reasoning summaries. Responses endpoints must
be HTTP(S) URLs without URL credentials, query parameters, or fragments; these
components cannot provide a non-secret replay identity. Items may only be replayed
to the same profile, endpoint, route model slug, wire model, speed, effective
service tier, and Daybreak access program (`access_program`, omitted when
`off`). Returning to an earlier model
or forking a run must not reactivate older items.

The Codex official-compaction request keeps the ordinary `include`
(`reasoning.encrypted_content`), as the Codex CLI does; only its history differs.
For `openai-codex`, the body's `prompt_cache_key` is one value per run (a UUIDv5
of the run ID) in every request of the run, so the provider cache affinity key
never changes inside a run. `x-client-request-id` is new for every request;
`session-id` and `thread-id` carry the same per-run value on every request of a run
(hosted web search included, whose body has no `prompt_cache_key`) and are omitted for a
request that belongs to no run. In a live comparison on the SIWC endpoint, cached tokens
were read for the ordinary turns only when both headers accompanied the key.
The legacy `OpenAI-Beta: responses=experimental` header is not sent.
See [Codex compatibility](dev/codex-compatibility.md).

Codex identifies the account by the Sign in with ChatGPT registration and
subject of the stored sign-in, which the requests of that credential account
share. Refreshing tokens for
the same account does not create a replay boundary; signing in to another
account does. API-key providers cannot
automatically detect an account replacement within the same profile: use a
**different profile for each account**, rather than replacing its external key
in place. API keys and access/refresh/ID tokens are never replay identities.

These items are not sent to Chat Completions or Anthropic wire formats. Official
Codex compaction uses the same replay eligibility rules; text summarization must
exclude them. Live API acceptance has not been tested for this feature.

GPT-5 and later models of `openai` and `openai-codex` profiles edit files with
the Codex-compatible `apply_patch` tool instead of `edit` and `write`. The
`edit_tool` key of a profile or model entry changes this for any provider; see
[apply_patch](apply-patch.md).

## Limiting concurrent requests

`max_concurrent_requests` on a profile limits how many inference requests the
profile has in flight at once. Leaving it out means no limit, which is the
behaviour without the key.

```toml
[providers.openai]
type = "openai"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-5"]
default_model = "gpt-5"
max_concurrent_requests = 2
```

The value is a positive integer; `0`, negative numbers, fractions and strings
are configuration errors. In the settings window, Providers has a **Max
concurrent requests** field for every provider: on the edit form of the kinds
the form writes, and under REQUESTS (with its own **Save limit** button) on the
read-only detail of the others (OpenAI API, OpenRouter, GitHub Copilot). It
accepts a whole number from 1 to 4294967295, refuses anything else before
saving, and an empty field removes the key (no limit). Like any other change to
a profile it applies at the next configuration reload.

The screen writes the key only when the value it shows differs from the
effective one: a limit that an included file (or an environment or
command-line override) gives is never copied into `config.toml`, and changing
or removing a limit that such a layer defines is refused with a message naming
the included file; edit it there. The same goes for a provider that only an included file
defines. A limit the file itself has, with its comment, is kept as it is unless
the value changes.

- **What counts.** The key is the profile name, not the provider type, account
  or model: every project, role, run and model of the running core that uses
  the profile shares one limit, and two profiles never share one even when they
  point at the same endpoint or credential. One slot is one call from the host
  to the profile's model: a chat turn, a structured-output call and its resend,
  a summary or compaction, `/btw`, an idle summary, a review request, a hosted
  web search and an image generation. A slot is held until the response or the
  failure, and for a stream until it ends, fails or is dropped. Quota reads,
  token refreshes, model lists and local tools do not use a slot, and a run that
  waits for a tool, a question or a child holds none. With a limit of `1`, a
  `/btw` question therefore waits for the turn that is running, and a review
  with a deadline counts the wait against it.
- **Where it applies.** The limit is shared inside one core, that is, one user
  configuration directory. It does not reach evaluation runs the core starts,
  offline benchmarks, another configuration directory or process, or anything
  outside evorch that uses the same account. A changed limit applies when the
  core starts and when a reload succeeds; a lowered limit never cuts a request
  that is already running, it only holds new ones back until the count is under
  it.
- **A request that waits.** It is sent as soon as a slot is free. For a profile
  that has both the native and the Agent SDK client (the `anthropic-subscription`
  type with the `anthropic-messages` protocol, the default), waiters get slots
  strictly in the order they began to wait, whatever the request is (a
  follow-up, a new run's first request, a summary, `/btw`): a slot that is
  returned goes to the head of the line, and nobody who arrives later takes it
  first. For every other profile there is no order guarantee between waiters.
  Neither kind has a wait timeout or a priority. The order is the order in which
  slots are given; it says nothing about the order in which requests finish.
  Which kind a profile is follows the configuration the core applied at start or
  at its last successful reload. When a reload removes the limit of such a
  profile, its waiters all get slots at once, in order. When a reload makes such
  a profile stop being one, or deletes it, the waiters already queued at that
  moment still get their slots first and in order; requests that arrive after
  the change queue behind them, and once those are served the profile races as
  for any other. A lowered limit never takes back a slot that was already given.
  Waiting is not a failure: it records no `RequestFailed`, starts no cooldown,
  and does not trigger a fallback, a model switch or a re-summary. The run card
  shows *Waiting for provider slot* while the run's own model request waits.
  Nothing about the wait is persisted: after a restart no slot is held and no
  wait is shown.
- **Choosing a member for a new run.** Only the first request of a new, unpinned
  run (no explicit model, no restored pin) looks at capacity: the member the
  route would pick is taken if its profile has a free slot, and only when it is
  full are the other members of the same routing pool tried in order, skipping
  those that cannot serve the request. On a profile that hands its slots out in
  arrival order, a member that someone is already queued for counts as full: a
  returned slot belongs to the first in line, so a new run does not take it and
  tries the next member instead. When every eligible member of the pool is
  full the run is pinned to the first eligible one and waits there; it does not
  move when another member frees up, and it does not go on to the next routing
  pool of the chain just because the pool is busy. The next pool is reached only
  when the current one has no eligible member at all. After that first request a run stays on its member
  however busy it is, and a request only moves to another member through the
  usual fallback after a real failure. Runs created by final review keep the
  member review chose.
- **A stopped profile.** When every candidate of a waiting stage is stopped by
  its quota rule, a new run is pinned to the first one and waits before it
  prepares its first request until the stop lifts; Stop and Cancel end it, and
  the wait does not count against `max_elapsed`. If the profile is stopped again
  while that request is being prepared, the run ends with the reason instead of
  sending. If a reload takes that profile out of the run's route while it waits,
  the run ends with the reason as well, and a reload that serves the profile at
  another endpoint ends the stop and the run sends there. A run forked from
  another conversation does not wait. Limitation:
  stop verdicts are not persisted, so a run restored after a restart waits again
  only if the new core has already judged its profile stopped; otherwise it
  sends.

## Claude subscription on the Agent SDK (the default for new runs)

A `anthropic-subscription` profile that leaves `backend` out starts its **new**
runs on the Agent SDK backend ([ADR 0048](adr/0048-claude-subscription-agent-sdk.md)):
evorch runs the pinned Claude Code in its sandbox, as a child of the core, on a
dedicated login that you make once in the settings (see
[Signing in](#signing-in)), and the run's inference goes through it. The browser sign-in
and the credential-store token of the native client are not used for those runs.
A run keeps the backend it started on: runs that began before this default
existed, or on an explicit native profile, stay native; runs already on the SDK
stay on the SDK, whatever the configuration says later.

The backend is supported where the pinned bundle is: x86_64 Linux with the
process guard and bubblewrap sandbox. The Claude subscription's Extra Usage
(paid overflow) must be **off** for the account; see
[Billing](#billing-and-extra-usage) below.

### Signing in

A Claude subscription provider that leaves `backend` and `sdk_live` out needs no
other setup: you sign it in from the settings, once, and evorch keeps the sign-in
itself.

1. Open **Provider settings** and choose **Add** › Claude subscription. Give the
   provider a name.
2. Click **Sign in**. evorch shows the Claude login page: open it (or copy the
   link) and log in as the account you want to use.
3. Paste the code the page shows after login into evorch. evorch checks that the
   account is on a plan with **Extra Usage off** and that the sign-in works
   before it keeps anything.
4. The form lists the models the account offers. Select the models to enable,
   choose a default, and **Save**. The sign-in is made the provider's own at that
   save, not before.
5. In a new setup (the running core has no provider yet), the settings ask for one
   **Restart** after the save, as they do for any first provider; do it once.

Each provider's sign-in is stored under
`<config dir>/claude-agent-sdk/p-<hash>/`: an `account` file that names the
account the provider is bound to, and a `store/` directory that holds the
login. Only the pinned Claude Code reads the login; evorch never reads it and the
native credential store is not used. The bundled Claude Code comes with the Nix
build of evorch; a build that carries none shows why the provider cannot sign in
(see [What the SDK backend does not do](#what-the-sdk-backend-does-not-do)).

- **Signing in again.** If the login expires, open the provider's account card and
  **Sign in** again, as **the same account**. The provider is bound to the account
  of its first sign-in; a different account is refused and nothing is changed.
- **A different account.** To use another account, add a **new provider**. Adding
  a provider again under a name that was used before keeps the earlier binding
  (the directory is named by the provider's name), so use a different name.
- **A lost or unreadable record.** If the `account` file of a provider is gone or
  unreadable, signing in is refused for that provider; add a new provider.
- **A rename** of a signed-in Claude provider is refused: the sign-in belongs to
  the name.
- **Extra Usage** must stay **off**; see [Billing](#billing-and-extra-usage).

Only one sign-in runs at a time in a core. It runs the same Claude Code, in the
same sandbox and behind the same restricted network access as a run, and it has a
place of its own besides the sessions counted in
[the resident limit](#limiting-resident-agent-sdk-sessions).

### Manual setup (advanced)

`sdk_live` makes the same backend start from a login you made yourself. A profile
that sets it is not offered the sign-in above, and the settings say that it is set
up in `config.toml`. Use it when you want to choose the store and the bundle
yourself.

1. Build the pinned bundle: `nix build .#claude-agent-sdk-bridge` in the evorch
   source tree. `bundle` is the resulting store path. It is never downloaded or
   found on `PATH`. The Nix builds of `evorch` and `evorch-core` carry the bundle of
   the same source tree (it is in their closure, so garbage collection keeps it,
   and `evorch-core --print-claude-agent-sdk-bundle` prints its path, or `none` on a
   build that carries none). A signed-in provider uses that bundled path by
   itself; the `bundle` of `sdk_live` is the one you set here. A build that is not
   a Nix build (the CI artifact included) carries no bundle and is not a way to
   distribute the SDK backend.
2. Make a **dedicated login** with the official Claude CLI for the account you
   choose, in a new directory only you can read (mode `0700`), for example
   `/var/lib/evorch/claude-profile`. The store may hold only the CLI's own
   `.credentials.json` and its lock files: a directory with anything else is
   refused at start. Do not copy the credentials of the native profile; sign in
   again. Sign in once in a scratch directory (`CLAUDE_CONFIG_DIR=<scratch> claude`,
   then `/login`), and move only `<scratch>/.credentials.json` (mode `0600`) into
   the store.
3. Write down the account you chose as `expected_account`. It is a digest of the
   account and organization UUIDs, not an e-mail address. From the scratch login:

   ```sh
   uuid() { jq -r ".oauthAccount.$1" <scratch>/.claude.json | tr 'A-Z' 'a-z'; }
   printf 'acct-%s\n' "$(printf '%s\0%s' "$(uuid accountUuid)" "$(uuid organizationUuid)" | sha256sum | cut -c1-32)"
   ```

   The value is never rebuilt from the credentials in use: a profile that is
   signed in again as another account is refused before anything is sent.
4. Put the three values on the profile:

   ```toml
   version = 3

   [providers.claude]
   type = "anthropic-subscription"
   credential = { type = "keyring", service = "evorch", account = "claude" }
   models = ["claude-sonnet-4-6"]
   default_model = "claude-sonnet-4-6"
   sdk_live = { bundle = "/nix/store/…-evorch-claude-agent-sdk-bridge-…", store = "/var/lib/evorch/claude-profile", expected_account = "acct-0123456789abcdef0123456789abcdef" }
   ```

   `sdk_live` is accepted only on `anthropic-subscription`, and not together with
   an explicit `backend = { type = "agent-sdk", live = … }` or `offline_mock = …`
   (both carry a launch of their own, so the launch would be given twice). `sdk_live` itself has no limit setting; to set
   [`max_resident_sessions`](#limiting-resident-agent-sdk-sessions), add
   `backend = { type = "agent-sdk", max_resident_sessions = 4 }` next to it, with
   no `live` and no `offline_mock`: the launch still comes from `sdk_live`. The
   limit is 10 unless some `agent-sdk` profile sets that value.
5. If the login expires, sign in again as **the same account** into a scratch
   directory and replace the store's `.credentials.json`; a different account is
   refused.

A profile that is neither signed in nor set up with `sdk_live` (an old profile
that only has the keychain reference) cannot start a new run: the run is refused
before it starts, with a reason that names what is missing. Nothing falls back to
the native client, to an API key, or to the old keychain token.

If a build older than this one still reads your configuration, it does not know
`sdk_live` and refuses the file. Before updating, add the explicit native
backend below, and add `sdk_live` after the update.

### Moving from native

A profile that has `backend = { type = "native" }` (for example `claude-personal`
and `claude-work`) keeps starting its new runs on the native client until you
move it. To move each such profile to the SDK:

1. Update to an evorch that has the sign-in (the Nix build).
2. Pick a time when no lane is about to start: a lane that starts on a profile
   that is not signed in yet is held (see
   [What the SDK backend does not do](#what-the-sdk-backend-does-not-do)).
3. In `config.toml`, remove `backend = { type = "native" }` from the profile and
   reload the settings.
4. In the Providers tab, **Sign in** for each profile. Each profile is bound to
   one account, so sign `claude-personal` and `claude-work` in as their own
   accounts.
5. Start a new thread and check the run: `evorch inspect run <id>` shows
   `@backend agent-sdk` in `route_pins`.
6. Leave the native keychain token in place until the runs that are pinned to
   native have ended. The SDK never reads it.

Runs that are already on native stay on native, and runs already on the SDK stay
on the SDK; only new runs change.

### Going back to native

The native client is deprecated and is planned to be removed (stage 4 of ADR
0048); do not use it for a new setup. A profile that still needs it can set the
backend explicitly:

```toml
[providers.claude]
type = "anthropic-subscription"
backend = { type = "native" }
credential = { type = "keyring", service = "evorch", account = "claude" }
models = ["claude-sonnet-4-6"]
default_model = "claude-sonnet-4-6"
# sdk_live = { … }   # may stay: it is how runs already on the SDK are ended
```

This changes only **new** runs. Runs that are already on the SDK finish and
resume on it (their copies and the dedicated store are left alone), and runs that
are on native go on as native. Nothing moves a run from one backend to the
other.

### Updating evorch

A provider that you signed in from the settings needs nothing here: the new
evorch carries its own bundle, the sign-in under the config directory is kept, and
the provider goes on running.

For a profile with `sdk_live`, the core and its bundle are one pinned unit: the
bridge protocol version is part of what a core expects, and a core refuses a
bundle of another version before anything is sent (the error names the setting
to correct). When you update evorch:

1. Get the bundle of the **new** source tree: `nix build .#claude-agent-sdk-bridge`,
   or, with a Nix build of the new evorch, the path that
   `evorch-core --print-claude-agent-sdk-bundle` prints (the bundle that build
   was made with). The bridge protocol is 13 in this release: a bundle of an
   older release is refused, as described below.
2. Just before you start the new core, set the bundle path in the setting you use
   to the new store path: `sdk_live.bundle`, or `backend.live.bundle` /
   `backend.offline_mock.bundle` where you use those.
3. Restart the core. A run that is already on the SDK resumes under the same
   session ID: the transcript copy it continues does not depend on the bridge
   protocol version.
4. If you forgot step 2, new launches and resumes end with an explicit error
   naming the bundle and the three settings; correct the path and reload the
   settings. Other threads are not stopped.

Change the path right before the restart, not earlier: an older core that reads
the new path refuses its **new** launches (running sessions go on).

### What the SDK backend does not do

The SDK backend serves a run's own inference and a few single-answer requests
(below). Two consequences follow, and they are why some profiles should stay
native.

- **A new run needs the sign-in above.** On a profile that is not signed in (and
  has no `sdk_live`), a new run, including a child run that a running lane
  starts, is refused before it starts, with `<profile> needs a Claude sign-in:
  Settings › Model Settings › Providers › <profile> › Sign in.` Nothing is sent
  and no other member of the role chain is tried, and the refusal is not retried
  automatically. When the profile cannot sign in at all, the reason says why: the
  build carries no Claude Code (use the Nix build on Linux x86_64), or its saved
  sign-in cannot be used (add a new provider). A lane that was refused stays held
  (a lane that had already started is suppressed after one failure and reported
  as needing a person) until you sign in; a lane that had already started then
  resumes when you continue it from the lane chat. A lane that has not started
  has to be opened again. The Settings assistant shows the same reason instead of
  starting.
- **Other requests of the profile stop.** Requests that are not a run's own
  inference or one of the requests below, and requests that ask for a structured
  output (other than a review's) or a forced tool
  choice, are refused with an explicit error; they are not sent to the native
  client. These are the compaction request, user
  simulation and judging, when the configuration points them at an SDK-backed
  profile. Point them at another profile or give the profile
  `backend = { type = "native" }`. A role chain that lists another member next
  still moves to it as before. A run that is on native keeps sending its own
  auxiliary requests (compaction and the like) over native.

### Title, routing and escalation review on the SDK

A title, a routing question and an escalation review are each answered by **one
disposable SDK session**, started for that request and ended with it. The session
has no host tool and no MCP server (a review has only the Claude Code's own
structured-output tool, which carries its verdict), and it never touches the
run's own session, its record or its transcript copy.

- **Two slots of their own.** These sessions are counted apart from
  `max_resident_sessions`: at most **2** at a time, waiting in order, so a full
  table of resident sessions does not refuse them. A tree that cannot be
  confirmed stopped keeps its slot until the core restarts. With the resident
  limit, the check slot and the sign-in slot (one sign-in at a time in the whole
  core; its login tree and its check tree never exist together), the core holds at
  most `max_resident_sessions + 2 + 1 + 1` process trees. The sign-in slot is not used
  until the settings can start a sign-in. The check slot keeps its existing behaviour: it is given back even
  when the stop of its process could not be confirmed, so that bound does not
  count a check process that may still be running.
- **A deadline.** A request waits for a slot, starts and answers within 120 seconds
  at most; the caller's own limit (30 seconds for a title and a review) may be
  shorter. A request that is cancelled or runs out of time is stopped and cleaned
  up; if the stop cannot be confirmed, its slot stays held and the error says how
  many are.
- **A review that does not complete is refused.** An invalid structured output, a
  refused credential (including one the Claude Code recovered from by itself), a
  rate limit or an unknown outcome refuses the review. It is not sent to another
  member of the role chain, not sent again as a plain prompt, and not sent to
  native. A title and a routing question follow the usual fallback.
- **When the SDK cannot answer a structured output** (a pinned Claude Code that
  lacks it) nothing is sent unless the profile names where to send it:

  ```toml
  [providers.claude.sdk_fallback]
  structured_output = "local"   # another profile, with a default_model
  ```

  The named profile answers the review with its `default_model` and nothing else.
  Without it the review is refused with an error that names this setting. The
  value must name an existing profile that is not the profile itself and not an
  `anthropic-subscription` profile.

### Web search on the SDK

A `web_search` call of a run on the SDK is answered by **one disposable SDK
session** of the same kind (it takes one of the same two slots, with the same
deadline, cancellation and clean-up), in which the Claude Code's own `WebSearch`
is the only tool. This is the one built-in tool the SDK backend ever enables, and
only in that session: the run's own session still has no built-in tool, and the
search session has no host tool and no MCP server. The answer carries the text,
the titles and URLs of the hits, and the usage of every request the search made.

- **A search that fails is a tool error, and goes nowhere else.** A refused
  credential, a rate limit, an unknown outcome, a session that did not search or
  found nothing: the call is a tool error. It is not sent to another search
  service (Exa, Tavily or the environment's OpenAI search) and not to native.
- **When the pinned Claude Code cannot search** nothing is sent unless the
  profile names where to send it:

  ```toml
  [providers.claude.sdk_fallback]
  web_search = "local"   # another profile, with a default_model and hosted search
  ```

  The named profile's hosted search answers with its `default_model` and nothing
  else; if it fails, the call is a tool error. Without the setting the call is
  refused before it is dispatched, with an error that names it. The value must
  name an existing profile that is not the profile itself and not an
  `anthropic-subscription` profile.

### `/btw` on the SDK

A `/btw` question of a run on the SDK is answered by **a fork of the run's last
confirmed position**: a disposable SDK session (one of the same two slots, with the
same deadline, cancellation and clean-up) that starts from a copy of the run's
transcript, made in a private directory of its own, up to the bytes the host and the
SDK confirmed, and carries a session ID of its own. The run's session, its transcript
copy and its history are not touched, and the question runs beside a turn that is
going on without waiting for it. A fork answers one question: a tool it asks for is
not answered and not run (the question ends with the same "the answer asked for a
tool" message as on other providers), and nothing is sent to the model after it.

- **Where it answers from.** The last confirmed position, which is the end of the
  run's last finished turn. A turn that is still going is not part of the answer. The
  question is checked against that position first (instructions, tool catalog, model,
  settings, conversation, account, bundle build); any difference is an explicit error
  and nothing starts, and a profile whose account changed is refused before the fork
  is given anything.
- **When there is no such position** the question ends with an explicit error: before
  the run's first turn has ended, after a core restart (the position is not saved),
  and after the run has ended or its thread was deleted. Ask again once the run has a
  finished turn; if the run moved on while you asked, asking again answers.
- **Cache.** A fork does not reuse the run's cached prefix, and the run's own cache is
  not changed by it: expect each `/btw` to cost a cold request. The next normal turn
  of the run reuses its prefix as before.
- **Updating.** This adds one bridge protocol step (11 → 12); update the bundle path as
  described in "Updating evorch".

The quota figures of the footer are not fetched for an SDK-backed profile.
The remaining known differences, such as images, hosted search and generation
settings, are listed in the ADR.

### Billing and Extra Usage

Extra Usage lets a plan account spend beyond its allowance. evorch cannot read
that setting reliably. Check it on the account's subscription page yourself
and turn it **off**, for each account you set up, and check again when you change
the profile or the account. At run time a launch is refused unless the service
reports that the overflow is off, and a run is stopped, before
anything more is sent for it, as soon as the service reports that overflow is or
may be in use; the error names what was reported and what to check. An ordinary
nearly-used-allowance notice does not stop a run.

## Limiting resident Agent SDK sessions

A profile that runs on the Agent SDK keeps one Claude Code process tree per
run alive between the run's turns. `max_resident_sessions` inside the
profile's `backend` table limits how many of these trees the running core
holds at once. Leaving it out means **10**. It is a different limit from
`max_concurrent_requests`, which counts only the requests that are inferring.

```toml
[providers.claude.backend]
type = "agent-sdk"
max_resident_sessions = 4
```

This form is enough for a provider you signed in from the settings: with no
`live` and no `offline_mock`, the `backend` table only sets the limit, and the
SDK is launched from the managed sign-in exactly as when `backend` is left out.
A profile with `sdk_live` can do the same, and keeps launching from `sdk_live`.
A `backend` that also writes `live` or `offline_mock` carries its own launch (one
of the two at most), and then `sdk_live` must be left out.

The value is a positive integer; `0`, negative numbers, fractions and strings
are configuration errors, and so is the key on any backend other than
`agent-sdk`.

- **One limit for the whole core.** The sessions are counted over every
  profile, so the limit is one value too, not one per profile. If any
  `agent-sdk` profile sets `max_resident_sessions`, that value is the limit of
  every `agent-sdk` profile, the ones that leave the key out included; two
  profiles that set different values are refused when the configuration is
  loaded, naming the second one. If no profile sets it, the limit is 10. The
  core applies it when it starts, before any run is restored, and again when a
  settings reload succeeds. Every launch asks under the limit in force at that
  moment, so a run that is restored or continued after a reload is held to the
  new value too; sessions that are already running are never cut.

- **What counts.** Every resident tree of the core, over all runs and all
  profiles: one that is starting, inferring, waiting for a tool result or for
  the next input, staged for a summary boundary, or stopping. A tree stays
  counted until it is confirmed stopped; one whose stop the process guard could
  not confirm stays counted until the core restarts, so the count never offers a
  place to a process that may still run. A session that ended its run, or whose
  launch failed, returns its place.
- **When a run ends.** Its process tree is retired; once the stop is confirmed,
  its resident slot is released even if an eligible transcript copy remains. If
  the stop cannot be confirmed, the copy is not kept and the slot remains held
  under the rule above. A copy is kept only for a non-cancelled child that
  finished naturally as `Done`, has a matching saved terminal snapshot, and
  passes the existing child-continuation checks. It is kept only after the
  process stop is confirmed, the on-disk record exactly matches the session's
  record, no write intent remains, earlier copies are removed, secret checks
  pass, and the released binding is written. A later request from its parent
  can then resume the same SDK session; the copy is not a resident process.
  Parent termination or `Stop` alone does not delete it. Cancelling the child,
  any other terminal case, or deleting its thread reclaims it.
  Follow-up still performs the existing ownership, profile/account, version,
  and confirmed-position checks; none are relaxed.
- **What happens when it is full.** Only a *new* session is refused, before
  anything of it is created: the run ends with an error that names the numbers,
  and says how to go on. No session that exists is stopped, evicted or treated
  as idle, and a session waiting for a tool is not an idle one. The resident-place
  waiting queue is paused, so a full table refuses new sessions immediately. To
  continue, finish or cancel another SDK run so that its session is released and
  start the run again, or raise `max_resident_sessions` and reload the settings.

- **What is not refused.** A session that replaces its own run's session at a
  summary boundary takes over the count of the one it replaces, so a full table
  cannot make a run lose the session it already has. There is no pool and no
  idle release while a run is live: an idle session keeps its place until its
  run ends.
- **The check slot.** The short process that re-checks a rotated credential over a
  running session's store has one slot of its own for the whole core: checks run
  one at a time, the others wait for it, and it is neither refused by a full
  table nor counted in the limit, so it never takes the place of the next session.
- **The sign-in slot.** A [sign-in](#signing-in) runs the Claude Code login, and then
  one short account check, in a slot of its own for the whole core: one sign-in at
  a time, neither refused by a full table nor counted in the limit. If the process
  guard cannot confirm that its processes are gone, the slot stays taken until the
  core restarts, and further sign-ins say so.

The native GUI can also change this limit: open **Settings > Providers**, select a
Claude subscription profile that runs on the Agent SDK, and edit **Max resident
sessions**. **Save and apply session limit** writes the setting and reloads the
models in one operation, so the running core uses it without a restart. Lowering
the limit never evicts live sessions; it only affects admission of new sessions.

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

## Model chains and fallback

A route under `[routing.routes]` is a pool of paths to the same model: each
candidate names a profile and, optionally, the model ID that profile uses for
it. Candidates also carry `speed` (`"standard"` | `"fast"` | `"ultrafast"`, default `"standard"`) and
`daybreak` (`"off"` | `"blue"` | `"red"`, default `"off"`), identifying members
by `(profile, slug, speed, daybreak)`. `ultrafast` and non-`off` `daybreak`
are Codex-only (`openai-codex-responses`); `fast` is valid on
`openai-responses`, `openai-completions`, and `openai-codex-responses`;
`image_generation` candidates reject non-default attributes. Before sending a
non-default attribute on Codex, evorch checks the immutable catalog snapshot:
candidates ruled out by a complete catalog list send zero inference HTTP and
advance fallback, whereas unknown capability metadata sends the request as
asked (intentional difference from upstream Codex). A role lists routes in priority order under `models`, and each entry sets
its own `reasoning_effort`:

```toml
version = 3

[[routing.routes."moonshotai/kimi-k3"]]
profile = "kimi"          # subscription
model = "k3"
[[routing.routes."moonshotai/kimi-k3"]]
profile = "neuralwatt"    # pay-as-you-go path to the same model
model = "kimi-k3"

[[routing.routes.claude]]
profile = "claude"

[agents.roles.planner]
models = [
  { route = "moonshotai/kimi-k3", reasoning_effort = "high" },
  { route = "claude", reasoning_effort = "medium" },
]
```

A role without `models` uses the route named after the role. A worker or
reviewer category without `models` inherits the role's chain. Strict loading
rejects a chain entry that names a missing route; a normal load warns and the
role fails when it is used.

When a request fails at one member of the chain, routing tries every other
member once: first the rest of the same pool, then the later pools, then the
earlier ones. Members that are cooling down are skipped, and a pool whose
members have all failed or are cooling down is left for the next one. The
member that failed first is retried last, and only when its failure was
transient (rate limit, timeout, transport, HTTP 408/429/5xx). When the chain is
exhausted the request fails with every attempt listed.

If a pool runs out on a transient failure whose `Retry-After` is short, the
request waits once and retries that pool before moving on. The limit is set
under `[routing]`:

```toml
[routing.fallback]
max_retry_after_wait_secs = 30   # default
```

The member that answers becomes the run's pin, and later requests in the run
start there instead of the chain head; the pin never moves back on its own.
Pins are saved with the run's snapshot, survive a restart or a settings reload,
and restoring a run whose pinned member is unavailable falls through to the
next member as above. A new run starts from the head of the chain.

### Compaction across a switch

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
  [apply_patch](apply-patch.md#history-and-model-switches).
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

### The settings window

Providers, Routing and Agent roles share one settings window with a tab for
each. The provider, routing and agent role entries of the settings menu open
the window on their own tab; opening another entry while it is open only
switches the tab. The window does not remember the tab after it closes.

- Switching tabs keeps every unsaved draft and error. **Save** writes only the
  current tab and the window stays open afterwards. **Close** is the single way
  out; it discards the unsaved drafts of all tabs. While a save is running, tabs,
  **Close** and a second save are disabled.
- Routing and Agent roles edit the same profile. While either tab has unsaved
  edits the profile selector is disabled and says so.
- A role binding without a route offers **Create route**. It keeps the role draft,
  adds the route to the Routing draft (an existing route of that name is shown
  instead of duplicated) and opens the Routing tab. A successful Routing save
  returns to Agent roles; a failed one stays on Routing with both drafts kept.
  Opening Routing directly or moving tabs by hand drops the way back.
- A provider save can add automatic routes to the saved routing. The Routing tab
  picks them up when it has no unsaved edits. With edits, the draft is kept; if
  the saved routing of the profile changed, saving it is disabled until you close
  and reopen the window, so the automatic routes are never overwritten.

### Editing chains in the GUI

The Agent roles tab edits the whole chain of a role or category. The first
picker sets the head route; each fallback entry below it picks one of the
defined routes and its own reasoning effort. Icon buttons (named for assistive
tools and shown as tooltips) move an entry up or down, remove it, or add a
fallback. Adding appends the first defined route the chain does not use yet. Agent roles, categories and the compactor are offered only routes
of chat models, and the Image generator only routes of image generation models
(see [Model kinds and the image generator](#model-kinds-and-the-image-generator)).

In the Routing tab, each candidate row offers Speed and Daybreak controls when
they are available for that profile and model. The chat model picker first
selects a provider and model, then its **Options** step offers that model's
available reasoning effort, Speed and Daybreak choices; **Apply** accepts the
selections together.

### Output limits

For Anthropic Messages, OpenAI Chat Completions, and OpenAI Responses, each
request resolves its output limit from explicit role/category
`generation.max_tokens`, the selected
model's preset `max_output_tokens`, then models.dev. Positive metadata values
are used; unknown limits retain the provider's default. The selected profile
and model are resolved again on fallback. Speed is a route attribute rather
than a model-ID suffix, so presets and catalog lookups use the selected model
slug.
Codex and Cursor do not automatically receive this limit because their wire
formats do not support that generation field.
`openai` profiles (OpenAI Responses) send this limit as `max_output_tokens`.
`openai-compatible` profiles (OpenAI Chat Completions) whose `base_url` is the
official OpenAI HTTPS endpoint (`https://api.openai.com`, port 443) send this
limit as `max_completion_tokens`, including reasoning tokens. Other compatible
endpoints and Kimi retain `max_tokens`.

### Automatic pools

Saving a provider in the GUI adds its models to the pools that serve the same
model. A model's identity is its models.dev `canonical_model_id` together with
its tier. The `+fast` suffix is not a tier indicator; any remaining `+fast`
model ID resolves as `Standard`. Provider ID segments (`fast`, `highspeed`,
`flex`, `eco`, `free`) define tiers, and auto-grouping never guesses non-default
candidate attributes or merges attribute-differentiated rows. Pools never mix
tiers or kinds (`chat` or `image_generation`). The catalog entry is found
through the model's `metadata_ref`, then the provider type's models.dev
providers, then the profile name, then a unique match across the catalog.
Models whose metadata is `manual` or `provider-default` are never grouped.

A pool's identity comes from its configured candidates, which must all resolve
to the same identity. Only pools that some role or category uses, including
the route named after a role without `models`, are considered, and a pool that
already has a candidate from the saved profile is left alone. When one enabled
model of the profile matches, it is appended at the lowest priority with
`auto = true`:

```toml
[[routing.routes."moonshotai/kimi-k3"]]
profile = "neuralwatt"
model = "kimi-k3"
auto = true
```

When several enabled models match, the GUI asks which one to add; a skipped
choice is not asked again in the session. Only a pool defined in the file
being saved is changed. When the pool comes from another layer (a file named by `include`,
`EVORCH_*`, the command line), the GUI reports that the model was not added
and leaves the file alone. Routing settings mark these candidates `auto`, and
they can be moved or removed like any other.

The addition is written once and is not recomputed on load. When models.dev
later lists an `auto` candidate under another identity than its pool, the GUI
warns once per session and leaves the configuration unchanged.

### Migrating from the legacy `+fast` suffix

The `+fast` model ID suffix is no longer a speed indicator and **no automatic
rewriting or compatibility parser is performed**. Update configurations that
used it manually:

1. **Consolidate `providers.*.models` and `default_model` onto real slugs**:
   replace `<slug>+fast` entries with the real model slug that the provider
   accepts (or merge them into a single `<slug>` entry).
2. **Add `speed = "fast"` to the intended route candidates**: move the fast
   intent into `[[routing.routes.<name>]]` using `model = "<slug>"` and
   `speed = "fast"` (for example, `{ profile = "codex-personal", model = "gpt-6-sol", speed = "fast" }`).
   Do **not** bulk-replace provider-native `-fast` / `-flex` IDs or arbitrary
   route names.
3. **Check named `role_profiles` and per-model overrides**: inspect
   `role_profiles.<name>.routing.routes`, `model_tool_descriptions`,
   `edit_tool`, `context_window`, pricing fields (`input_price`, `fast_price`,
   etc.), and `preset` entries where `<slug>+fast` had separate settings.
4. **Re-select saved chat preferences and pins**: re-choose any saved thread
   model selection or pinned candidate that previously pointed to `<slug>+fast`
   so the run switches cleanly via a single model-switch boundary.
5. **Remaining `+fast` IDs become literal slugs**: any `<slug>+fast` left in
   `providers` or `routing` is treated as a literal model ID (standard tier)
   and validated/sent as written rather than triggering `service_tier = "priority"`.

## Model kinds and the image generator

Each model of a profile has a kind: `chat` for conversations, or
`image_generation` for image generation ([ADR 0038](adr/0038-image-generation.md)).
A model entry may set it explicitly; otherwise it is inferred from the model
ID. IDs starting with `gpt-image-`, `chatgpt-image-` or `dall-e-` (ignoring
case) are `image_generation`, and every other ID is `chat`. An explicit `kind`
always wins, so a model the inference gets wrong can be corrected:

```toml
[providers.openai]
type = "openai-compatible"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = [
  "gpt-5",                                                   # inferred: chat
  "gpt-image-1",                                             # inferred: image_generation
  { id = "house-painter", enabled = true, kind = "image_generation" },
  { id = "gpt-image-notes", enabled = true, kind = "chat" },
]
default_model = "gpt-5"
```

Existing files need no migration: entries without `kind`, including plain
strings, keep loading and are inferred. A route candidate's kind is that of the
model it sends to: an explicit `model` uses that model's entry on the profile
(or the inference when the profile does not list it), and a candidate without
`model` uses the profile's `default_model`. A profile's `default_model` must
therefore be a chat model.

The kinds are checked in both directions:

- Every candidate in the chains of agent roles, categories and
  `agents.roles.compactor` must be `chat`. This includes a role without
  `models` that uses the route named after it.
- Every candidate in the `agents.roles.image_generator` chain must be
  `image_generation` and belong to an `openai` profile. A Codex candidate is
  rejected with the route, the candidate and how to fix it.
- One route never mixes chat and image generation candidates.

Strict loading rejects a violation with the chain or route path, the route and
the model. A normal load only warns, and the affected chain then fails when it
is used: before a conversation or summary request is sent, the runtime refuses
a chain that contains a non-chat member with a typed error, so no prompt
reaches an image model. The chat model picker never lists image models.

`agents.roles.image_generator` is a chain like `agents.roles.compactor`: it is
never started as an agent and accepts no category. With no `models`, image
generation is disabled; there is no fallback to a route named after the role.
For example, generate with an OpenAI API key profile:

```toml
[providers.openai]
type = "openai"
api_protocol = "openai-responses"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-5", "gpt-image-2"]
default_model = "gpt-5"

[routing.routes]
openai-image = [{ profile = "openai", model = "gpt-image-2" }]

[agents.roles.image_generator]
models = [{ route = "openai-image" }]
```

Composing an `openai` profile for chat uses the Responses API, not the image
generation endpoint.

In the GUI, models added to a profile, whether typed in or picked from the
fetched list, are saved with their inferred kind written out, and each model row
has a kind picker. Models already in the file keep the form they were written
in. Image models are never offered as the default model. Agent role settings have an Image generator section next to the
compactor, showing "Disabled (generate_image unavailable)" while its chain is
empty. Each chain picker offers only routes of the matching kind (routes
without candidates fit either), a configured route of the other kind stays
visible and is flagged, and saving role or routing settings is refused while a
chain or route mixes kinds. In routing settings, a candidate's model override
offers only models of the kind the route's other candidates share.

Every GUI config save (providers including deletion, role profile creation,
replacement and deletion, routing and renames, automatic grouping, project
profile selection, sandbox, and self-improvement) uses an explicit layered save
context. The final TOML text is prepared once, checked for file-local structure
and credential safety, then composed by the normal loader at the target's
original layer position. The raw text follows the same per-file migration,
merge order and finalization as a disk reload; legacy `logical_model` and
Oracle/Advisor bindings therefore have the same meaning before and after a
save. All top-level and named profiles, even unselected ones, are checked for
model-kind and image-provider constraints. The checked bytes are the bytes
written atomically (or returned by preview), not a new serialization.

Registrations and chains may live in different files. Deletion, renaming and
reference updates happen before validation. If the final result is invalid,
the original file is unchanged and validation creates no temporary file.
This also means an unrelated save is refused when another, inactive profile
already has a kind/provider mismatch; repair that profile before saving.
Undefined routes retain their existing warning policy rather than making all
saves equivalent to strict loading.

A save target must be a path actually read by the supplied load options. A
missing main file can be created; a new, undiscovered included file or a target masked
by a current-format `file_overrides` value is rejected explicitly. No neighboring
configuration directories are inferred from the save path. Non-GUI consumers
can explicitly choose `StandaloneSaveContext`, which treats the file as the only
user layer plus built-in defaults and reads no home, included-file, env or CLI layers.
The evaluator's preview/apply uses its actual user configuration layers,
including the files the main file's `include` list names. Preview text, effective override diagnostics and commit all
come from the same `ValidatedSave`. After user approval it revalidates the exact
approved bytes against the current layers, so a kind change in an included file while
waiting cannot bypass the save checks.

Codex model intent is separate from layer context: `ExplicitModels` requires an
enabled chat default, so a GUI edit changing or removing its last chat model
(including deleting all models) fails before saving. `BuiltinDefaults` explicitly
requests the built-in Codex models/default and requires both input fields empty;
this intent is available in both standalone and layered contexts.
