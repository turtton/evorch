# Single-core migration: integration PRs and ownership (ADR 0045)

Feature PRs of the migration never edit the shared registration. An
*integration PR* ("S0", "S1", ...) lands it first; feature PRs branch from the
`origin/main` that contains it. This page records what S0 fixed.

## What S0 fixed

| Area | Contract |
|---|---|
| Protocol | The ten namespaces `settings`, `auth`, `diagnostics`, `memory`, `improvement`, `evaluation`, `pull_requests`, `maintenance`, `artifacts`, `browser` stay reserved; each has an empty samples slot (`tests/common/areas/<area>.rs`) and an empty golden file (`tests/golden/areas/<area>.json`). No capability is added. |
| Shared DTOs | `workbench_protocol::operation` (operation id, state, view) and `workbench_protocol::management` (memory, improvement and evaluation identity, status, actions, denial reasons, `Present/Missing/Problem`). They are not operations of any namespace yet. |
| Host | `Areas` has a placeholder service per namespace (`areas/<area>.rs`). `AreaHandles` also carries `credentials`, `reload_models`, `evaluations`, `evaluator` and `database`. Every command adapter takes the acceptance `HostCommandPermit`. Restart classification of an area's commands lives in `<area>_command_access` in its adapter. |
| GUI | `core_client/features` has a placeholder feature per namespace; none is available, none draws or sends. |
| CLI | `main.rs` only starts logging and calls `evorch::cli::dispatch`; the commands that reach the core have a module in `cli/` (`run`, `eval`, `reindex`, `backfill`, `core_admin`); the local tools (`maintenance` but `backfill-events`, `inspect`, `eval clean`, `benchmark`) are handed to `evorch-offline` (`cli/offline.rs`, see "Stage 19b-C D2"). The online `backfill-events` has its own parser (`evorch::backfill`). Arguments and exit codes are unchanged. |
| CI | `scripts/contract-test-filters.sh` registers the cache target `core_settings_cache`. The filter is a central file: a new cache target is registered by the integration PR that precedes its feature PR (nextest rejects a name that matches no binary, so that PR also adds a placeholder file for it). `scripts/central-files.txt`, `scripts/feature-scopes.txt`, `scripts/check-central-files.sh` and `scripts/ci-scope-gate.sh` keep a feature PR out of the central files, and the `scope-gate` job of `ci` runs that check on every PR. `scripts/check-core-client-refs.sh` keeps `core_client` from naming internal crates beyond its baseline, in every form Rust accepts: `crates/core-client-refs` reads each file with `syn` (run through `scripts/check-core-client-refs.sh`): `use` trees (groups, `as` aliases, `::crate::`, raw identifiers), paths in expressions, types, patterns and attributes, the tokens of macro invocations and definitions, and lexical scopes (a module or block that defines `storage` hides the crate there only; `::storage` always means the crate; macro metavariables are not crate names). It is a leaf crate with no workspace dependency, in the `support` test group; it adds one package to `Cargo.lock` (its dependencies `syn`, `proc-macro2` and `tempfile` are already locked). Limits: the macro scan is conservative (a token sequence that looks like a path from a crate counts, except the arguments of `stringify!`, `concat!` and the other text macros); a module in a file that is not `.rs` (`#[path]`, `include!`) is not followed; and it targets references written by mistake, not ones hidden on purpose. |

## Operations and the restart permit

A handler never waits. Work that waits or blocks becomes an operation that keeps
the permit it was accepted with until its outcome is settled. **Waiting for a
person (an authentication callback, a confirmation) holds no permit**: a planned
restart or a shutdown ends that wait and the operation settles as `Cancelled`
(`CancelReason::Restart` / `Shutdown`); when the wait ends by itself, the
operation enters the restart gate again at the point where it writes its result.
PR 10 must show this: a restart requested during a login wait seals without
waiting for the login, and the login ends in a settled state. The full contract
is the module documentation of `workbench_protocol::operation`.

## PR 10: settings and auth

The `settings` and `auth` namespaces are implemented in the core
(`areas/settings.rs`, `areas/auth.rs`), the adapters, the desktop features and
the Web API at once. Operations (`save_document`, `save_provider`, `save_provider_request_limit`,
`delete_provider`, `reload_models`, `save_api_key`, `start_login`, ...) are
accepted at once and settle through `settings_operation_completed` /
`auth_operation_completed`.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| R1: a login wait holds no restart permit; a planned restart or shutdown ends it as `Cancelled(Restart \| Shutdown)`; the result is written only after entering the gate again | `areas/auth.rs`, `areas/auth/login.rs` | `workbench-host/tests/commands_suite/auth_login.rs` (a restart requested during the wait seals without the login, and the login ends settled) |
| A login's preparation (reading the profile, binding the callback port) runs in the tracked operation task, the handler only looks at memory, and the accepted permit is held until the login waits for a person | `areas/auth.rs`, `areas/auth/login.rs` | `auth_login.rs` (a held preparation does not block the handler and keeps the profile; a cancel during it ends the login) |
| Whatever way a login ends, its callback listener and flow are released before the outcome is written | `areas/auth/provider_logins.rs` (`LoginFlow::release`) | `auth_login.rs`, `provider_logins.rs` unit tests (real listeners are bound again after the release) |
| Cursor signs in with a dashboard API key through the provider's own exchange; the typed key is kept inside the stored login bundle (the provider re-exchanges it to renew the short-lived access token), in the safe credential store under the profile's account, and no query, event or operation result ever returns it | `areas/auth.rs` (`LoginStarter::exchange_api_key`) | `auth_login.rs` (`a_cursor_api_key_is_exchanged_and_stored_as_a_login`) |
| `applied_revision` is exactly the file the reload hook composed from: a reload and the saves are serialized by one lock from the read of the revision to the end of the hook, so the hook runs once per reload and a save accepted meanwhile waits (its operation stays pending; queries and other areas go on). A revision is a content hash, so only this serialization (not a compare after the hook) tells A, B, A apart. If the hook fails it may already have replaced some of the models (the startup one, then a project that did not load), so no file is known to be what the runs use: `applied_revision` becomes `None` with the failure in `apply_failure`, and stays so, whatever is saved next (a file put back has the hash that was applied before, and is not shown as applied), until a reload succeeds; the GUI says the state is unknown and why. A slow re-read never replaces a newer snapshot; every change is announced | `areas/settings.rs` | `settings_save.rs` (a save accepted during a held reload waits and the hook composed what was marked applied; a failed reload leaves the applied state unknown until one succeeds; a stalled reload; overlapping saves and reloads), `gui/.../settings/tests.rs` (an unknown state is shown with its reason, not as applied), `evorch-core/tests/core_settings_cache.rs` (the replaced model is observed at a second endpoint and the next request still extends the sent prefix) |
| An operation the restarted core does not know is *unknown*, not running (a login still being prepared has no session yet: `not_found` for the session is answered by asking for the operation, and only an operation the core does not know either is lost): the screen is not busy for ever and the draft is kept; text typed while a save runs is not discarded when it ends | `gui/src/core_client/features/{settings,auth}.rs` | the feature tests of both |
| `core.restart.targets` is changed by a whole-document settings save only over a verified local connection (the Unix socket peer is the core's own OS user); it cannot be added, removed, repointed or omitted by a Web or unverified client, nor by a partial save, judged inside the revision lock and again just before the file is replaced | `areas/settings/store.rs` on `config::reject_restart_target_changes` | `workbench-host/tests/settings_save.rs`; through the real desktop screen and the real Web HTTP API in `core-client-e2e/tests/screens_suite/settings_restart_targets.rs` |
| A save never rewrites a sent provider prefix; a reload replaces the model of the projects and the next request still extends what was sent | `bootstrap` reload hook (`SwitchableModel::replace`) | `evorch-core/tests/core_settings_cache.rs` (the replacement is observed at a second endpoint) |

### Threat model: remote control

With `[web] enabled` and Tailscale Serve (`docs/config/evorch-core.md`), whoever
passes Tailscale's authentication and ACL can issue every command of the
protocol, with the provenance of a human on the Web surface. Settings and auth
are the commands where that matters most, so:

- **Restart targets are changed only over a verified local connection.** A
  restart target is an executable the core starts on a planned restart. If a Web
  client could rewrite it, one settings save would be the start of an arbitrary
  program, so a save that changes `core.restart.targets` (adds, removes,
  repoints or omits a target) is accepted only when the core itself verified the
  connection: the Unix socket peer is the same OS user as the core (the proof
  `VerifiedLocal`, issued from `verify_unix_peer` and not claimable by a
  client). Every other save that would change them is refused (permission
  denied, with a reason the screen shows; the file is untouched): a Web client
  (loopback and Tailscale Serve included, whatever its Host, Origin or session),
  an unverified connection, and a client that only says it is the desktop. A
  save that keeps them as they are needs no proof, and partial saves (provider,
  route, role, feature) never change them. The check compares the targets of the
  file as it is (the whole text of a document save, the file after a partial
  save) and of the effective configuration (all layers), so a key moved to
  another layer or spelled in a form the parser reads differently does not pass;
  an omission counts as a removal. When the file as it is now cannot be loaded
  or compared, the targets the core started with are not taken for the file's:
  only a verified local connection may save unless the file's own raw
  `core.restart.targets` and the candidate's are the same. The proof is checked
  under the same lock as the revision comparison and again just before the file
  is replaced, so a connection that ended meanwhile writes nothing. A saved
  change does not run or approve a restart; the target list is read again when
  one is prepared.
- **A save is checked as the core would load it.** `save_document` accepts only
  text the core's own strict loader (`Config::load_strict`, the load the core
  starts with: an unknown field or a wrong type is refused, not dropped) accepts.
  A typed save (`save_provider`, `delete_provider`) does not edit a file that
  loader already refuses, and puts back a result it refuses. A whole save keeps
  the mode of the file it replaces. The scratch copy the check loads is
  owner-only (0700 directory, 0600 files). The revision is compared in the
  same critical section as the write, so two clients saving one revision end as
  one success and one `stale_revision`.
- **Secrets are write-only.** An API key travels once inside `save_api_key` and
  goes straight to the credential store. It is not in any operation, event,
  receipt, log line or repeat-detection digest, and no query returns it; the
  snapshot says only whether a credential is present (and, for a login, when it
  expires). `SecretValue` redacts itself in `Debug`.
- **Logins.** The authorize URL is built by the core. A Codex or Claude login
  listens on a loopback port of the machine that runs the core, so a person on a
  phone finishes it by pasting the redirect address (or code) into the client;
  the pasted text is checked against the `state` the login started with and is
  accepted once, whichever of the listener and the paste arrives first. The
  listener is released when the login ends, however it ends. Cursor's API-key
  sign-in goes through `save_api_key` and the provider's exchange. The typed
  key is *kept*: it is stored inside the login bundle the exchange produces
  (`CursorTokenBundle.api_key`), because the provider renews the short-lived
  access token by exchanging the key again. The bundle lives in the safe
  credential store under the profile's account (the same place as any other
  login) and is never sent to a client: the key is not in any status, event or
  operation result, and a refused exchange stores nothing. Neither
  the callback nor the pasted text is logged or stored. Only the owner of the
  Web session's network position can finish a login, so a login started over the
  Web is as trusted as Tailscale's boundary and no more.
- **Not a boundary:** `allowed_hosts` / `allowed_origins` stop a browser page
  from another origin; they do not tell two Tailscale users apart. Do not expose
  the Web port through a public reverse proxy.

### Known constraint: the Evaluator's reload path

The Evaluator's reload (`bootstrap/mod.rs`, the `evaluator.reload` closure)
calls the same hook directly. It does not go through the settings area's writer
lock or its snapshot, so a reload it starts is not serialized with a save and
does not move `applied_revision` (or mark it unknown when it fails). The
settings area's own reload, which is the one a client can start, is
unaffected. Routing the Evaluator through the area is outside PR 10's scope
(`bootstrap/mod.rs` is a central file); it is handed to the integration PR or
17c.

## Who edits what after S0

See `scripts/feature-scopes.txt` (the machine-readable form) and
`scripts/central-files.txt`. A feature PR changes only the files of its own
areas: `workbench-protocol/src/namespaces/<area>.rs` (or `<area>/`), the
adapter `ingress/namespaces/<area>.rs`, the service `areas/<area>.rs`, the GUI
feature `features/<area>.rs`, and the area's samples and golden file. The
cache scenarios it adds go into the target S0 registered.

## The scope gate

The `scope-gate` job of `ci` (a need of the aggregate `ci` job) runs
`scripts/ci-scope-gate.sh` on every pull request, with the full history so that
the merge base with the target branch exists. The scope is the head branch name:

- `<type>/pr<N>[-slug]` (`feat/pr10-settings`, `feat/pr17e-offline`) is a feature
  PR. Every changed file must be outside `scripts/central-files.txt` and inside
  that scope in `scripts/feature-scopes.txt`.
- `<type>/s<N>[-slug]` and `<type>/integration[-slug]` are integration PRs. They may
  change central files; the check only lists them.
- Any other branch is not part of the migration and is not checked. The gate
  is therefore opt-in by naming, and the Orchestrator names every migration
  branch. The name is fixed when the PR is opened, so editing the PR description
  does not rerun CI.

A diff that cannot be computed (an unknown base) fails the gate; it never counts
as "no changes". To run it locally: `scripts/check-central-files.sh --scope pr10
--base origin/main`.

A change to a central file goes through the Orchestrator into the next
integration PR.

PR 16a-1 (#610) is the one exception the Orchestrator approved: it adds two
lines to `scripts/ci-test-groups.json` (a central file) for its renderer crates,
which are not in the `pr16a1` scope either. Its branch `feat/renderer-helper`
carries no `pr<N>` scope, so the gate does not check it. A rename to
`pr16a1-...` would make the gate refuse it, which is intended: the renderer
crates enter through the small integration PR that R2 asks for once the
measurement is accepted.

## I-14: the conditional update of the management screens

Stage 14 moves the update operations of `memory` and `improvement` into the
core. I-14 is the integration PR that lands what they share. It publishes no
operation, command or capability.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| A conditional update reads the entity, compares the revision, judges the action and writes in one `IMMEDIATE` transaction on the existing single writer (`StorageHandle::update_memory` / `update_improvement`, module `storage::management`). The host never reads first and writes afterwards; there is no second writer and no GUI write to the database. | `crates/storage/src/management.rs`, `writer.rs` (`Command::UpdateMemory` / `UpdateImprovement`) | `crates/storage/tests/control_suite/management_cas.rs` (barrier races, no sleeps) |
| Three refusals are distinct and judged in this order: `NotFound` (the entity is gone or never existed), `StaleRevision { current }`, `Denied(Denial)` (the state forbids the action, for example rejecting a favorite lesson). A refusal writes nothing, so the revision does not move, and the writer keeps serving. | `CasRefusal` | `the_three_refusals_are_distinct`, `a_failed_write_rolls_back_and_the_writer_keeps_working` |
| `Applied { revision }` carries the revision after the write; `Unchanged { revision }` is a successful no-op (attaching the draft already attached). Learning, validation, promotion and intake writes go through the same writer, so an update that names a revision from before one of them is stale instead of overwriting it. | `CasOutcome` | `a_learning_write_*`, `a_folded_duplicate_*`, `an_update_that_changes_nothing_keeps_the_revision` |
| The read side and the update share one definition. The lesson revision is `Database::memory_revision` (the count of status rows and favorite changes of the ledger), the candidate revision is `improvement_revision` (the first eight bytes of SHA-256 over the JSON of status, occurrences, last seen, reopen count, reopen time and draft path), and the shown `actions` are `memory_denial` / `improvement_denial`. The stage 13 wire DTOs and values are unchanged. | `areas/memory.rs`, `areas/improvement.rs` call the storage functions | `crates/workbench-host/tests/commands_suite/management_cas_parity.rs` (the shown revision and actions equal what the update accepts, in every state; the improvement digest is pinned) |

Notes for stage 14:

- `expected_revision` of a command is the wire `Revision` the read side showed.
  Map `CasRefusal` to the stale, not-found and denied errors, and `Denial` to
  `DenialReason` with `areas::memory::denial_reason`. `Unchanged` is a success.
- Triage writes nothing but `AttachDraft`. The host makes the draft from safe
  references and the core never sends it on its own. A path that is not a valid
  draft reference is a storage error, not a refusal.
- `pr14` owns `crates/storage/src/management.rs`, `management/*` and
  `crates/*/tests/management_cas*`; `writer.rs` stays central. A needed new
  operation goes through the next integration PR.
- I-14 also registers the cache target `core_pr_cache` of PR 15 (a placeholder
  file, in `CACHE_CONTRACT_FILTER`). `scripts/tests/test_check_central_files.sh`
  checks that every binary named in the cache filter has a test target.

## PR 15 (part A): pull requests in the core

Stage 15 is **not complete**. This part moves the pull request operations of
the `pull_requests` namespace into the core (protocol, host area and ingress
adapter, the desktop `core_client` feature, `core_pr_cache`). The GUI screens
still reach the pull request service and the database directly; switching them
is part B (below).

The pull request service of the runtime stays the only writer and the only place that decides. The area
(`workbench-host/src/areas/pull_requests.rs`) only translates: it never runs
`gh`, never writes the database and never decides whether an automatic notice
may be sent.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| Link, unlink, refresh, candidate confirm/dismiss, auto-fix policy, budget reset, destination change and the manual notice are commands answered at once with a pending operation; the work runs as a counted area task that keeps the restart permit it was accepted with until the outcome is settled. A handler never waits | `areas/pull_requests.rs`, `ingress/namespaces/pull_requests.rs` | `workbench-protocol/tests` (golden, contract), `evorch-core/tests/services_suite/pull_requests_core.rs` |
| Races and resends: a link or unlink quotes the lifecycle revision, a policy change quotes the link and the policy revision, and the service compares them inside its writer, so two clients that read the same revision end as one success and one `stale_revision`. The same operation id with the same request joins the operation (applied once); the same id with another request is a `conflict`. The operation table keeps 64 outcomes for reading, and the area keeps the id and request digest of up to 8192 accepted commands beside it and never evicts one: a request sent again after its operation left the table is answered as an unknown outcome (`outcome_unknown`, never run a second time), and its id still conflicts with another request. When that memory is full a new id is refused with `limit_exceeded` before it is accepted, until the core restarts; ids it already knows are still answered. A refresh sent again while a fetch runs joins one follow-up | the service's writer; `areas/settings/operations.rs` (shared operation table), `areas/pull_requests.rs` (`Seen`) | `pull_requests_core.rs` (two clients racing to link and unlink; a command sent again, also after its operation was evicted; a refresh joining one follow-up) |
| An outcome that is not known is never a success: a failure after the effect may have been written, and an operation cut off by a panic or by the host stopping, settle as `outcome_unknown`. A client whose reply was lost asks for the operation; when the restarted core no longer knows it, the screen shows "unknown" and reads the thread again | `areas/pull_requests.rs` (`Failure::unknown`, the task guard), `core_client/features/pull_requests.rs` | `core_client/features/pull_requests/tests.rs` (a lost reply is checked by operation id and never shown as done; a stale command reads the thread again) |
| A fetch cut off by the core stopping is never committed: the answer that arrives after the drain has nowhere to go, and after a restart the link is still there with no facts from the cut-off fetch. The existing drain contract is unchanged | the service's fetch commit, the area's counted operation tasks | `pull_requests_core.rs` (`a_fetch_cut_off_by_the_core_stopping_is_never_committed`) |
| The auto-fix budget and the one notification of a limit stop are decided in the core only. The service (`PullRequestService::take_limit_notification`) reads the stop, checks the destination and the link revision and claims the notification through the storage writer's compare-and-set; the area only publishes the event for the caller that got the claim, so several clients (and several cores on one database) tell the person once, and none starts a second automatic fix | `runtime/src/pull_requests/service/coordinator.rs` (`take_limit_notification`), `storage::pull_request_auto_fix`; the area only translates | `coordinator/tests.rs` (`a_limit_stop_is_claimed_once_however_many_callers_ask`), `pull_requests_core.rs` (`the_limit_stop_is_announced_once_for_every_client_together`) |
| Events name the thread and the pull request and never carry the facts; the client reads the thread again | `translate` in the area | the protocol golden files |
| Cache: the commands and one automatic fix notice on the production wire keep the sent prefix and the affinity key (input-derived mock cache, independent wire assertions); the GUI path is covered by `pull_requests_cache` | `evorch-core/tests/core_pr_cache.rs` | the same, in `CACHE_CONTRACT_FILTER` |

### Hand-over to part B (done in part B as far as the scope allows)

The old GUI keeps two direct paths: `gui/src/runtime_sink/pull_requests.rs`
calls `PullRequestService` directly and `gui/src/app/pull_requests.rs`
(`StoragePullRequestReader`, the limit-notice claim) reads and claims in the
database directly. The scope of `pr15` does not cover these files, and ADR 0045
§12 removes the old embedded GUI and its verification infrastructure in A,
separates non-owner responsibilities without behavior changes in C0, removes
the ownership machinery in C (PR 20), then removes GUI internal-crate
dependencies in 19b-G and zeros the full allowlist, including CLI, in 19b-C.
These paths are not rewritten here. The boundary allowlists hold no entry
specific to pull requests, so nothing is dropped from them here.

## PR 15 (part B): the `core_client` pull request screen

Part B closes what the screen needed before 19a can make the core client the
default:

- A `limit_exceeded` refusal is shown by its advice. `RetryAdvice::Never` (the
  area's memory of accepted commands is full) says only a restart of the core
  clears it; `UserActionRequired` (every kept operation is still running) says
  to wait for them. Neither is sent again. `FeatureError` carries the server's
  `retry` for this (`connection.rs` sets it; additive, other constructors
  leave it `None`).
- The reason an automatic fix stopped (other than the spent budget) is shown.
- The restart test in `pull_requests_core.rs` says what it checks: the restart
  gate driven directly, not the coordinator. The coordinator's order (producers
  drain, Sealing, host gate drain) is covered by the M2 drain tests.

The remaining GUI differences are not all 19a blockers:

- **Management update operations:** retain the existing link, unlink, refresh,
  candidate confirm/dismiss, auto-fix toggle, budget reset, destination change
  with confirmation, manual notice and limit notice from the event. Any
  missing update operation needed by the existing management workflow is in
  scope for 19a.
- **Incorrect or misleading display:** stale/cooldown information, mismatch
  state, disabled-action reasons, or outcome text must not claim facts that are
  false. Correcting a false or misleading claim is in scope; adding full
  read-only parity is not.
- **Deferred read-only parity:** sidebar badge and CI glyph; inline candidate
  chips by tool call; harness card; notifications pane and OS notifications;
  CI summary checklist; additional mismatch warnings; stale/cooldown status
  lines where their absence is not misleading; hover reasons where they do
  not hide a false claim; fork/rewind link-inheritance display; and a linking
  dialog (the screen has an inline field). These may follow 19a.

## CLI to core: the shared client (integration PR before 17c and 17d-2)

Commands that run in the core (`eval`, then `reindex-threads` and
`maintenance backfill-events`) reach it through one module,
`crates/evorch/src/cli/core_client.rs`. It knows no namespace; a command adds
only its own commands, queries and DTO handling on top.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| Connect-or-start is the launcher's (`core_launcher::Launcher`), never a second implementation: racing clients, a core that exits with "already running" and the single cold-start attempt stay there. The module only says how the client got attached (`Attach::{Existing, Started, Joined}`). A failed launch is `CliError::Unavailable` and the command ends: there is no embedded fallback and the configuration database is not opened by the CLI | `core_client::connect_core` | `core_client` unit tests (a scripted connector: started, existing, joined after a wait or an `AlreadyRunning`, two racing launches, a launch that gives up) |
| The CLI sends no provenance; the core attaches it from the connection (`Surface::Cli` is the core's to set). The client introduces itself as `evorch-cli` with a per-process id | `core_client::client_config` | `core_client` unit tests |
| A command whose reply is lost is `CliError::OutcomeUnknown` and is **never** sent again; the caller reads the operation (or says the outcome is unknown) | `core_client::send` (the client has no retry) | `core_client` unit tests (exactly one request written) |
| An operation is waited for with no clock: `wait_settled` opens the subscription before the first read, reads again after each event the caller names, and re-subscribes when a subscription ends on a live connection. A lost connection (a clean close, or a frame cut off in the middle), or an operation the core no longer knows (`Step::Unknown`), is an unknown outcome, not a failure and not a success | `core_client::wait_settled` | `core_client` unit tests (read again after each relevant event, an unnamed event wakes nothing, a closed connection, a connection cut off mid-frame while reading or subscribing, an unknown operation) |
| Exit codes of ADR 0045 §10 (0, 1, 3, 130) | `core_client::exit` | `core_client` unit tests |

- The integration PR also adds five dependencies to `crates/evorch`
  (`core-launcher`, `core-instance` for the configuration identity, and
  `workbench-client`, `workbench-protocol` and `uuid` for the client id),
  registers the module in `cli/mod.rs`
  and registers the cache target `core_eval_cache` of PR 17c (a placeholder
  file, in `CACHE_CONTRACT_FILTER`). The scope `pr17d` already covers 17d-2.
- `scripts/workbench-boundary-allowlist.txt` keeps `evorch eval normal 17c`
  until 19b: `eval clean` stays outside the core (ADR 0045 §10 names run, report
  and rejudge) and still uses the `eval` crate.
- This PR is the client side only. The core still records every Unix-socket
  connection as `Surface::Desktop` (`crates/evorch-core/src/unix.rs`, where the
  provenance is fixed), so a CLI connection is not yet recorded as
  `Surface::Cli` as ADR 0045 §6 requires. Making the core record the surface
  the connection declares is done in 17c or later, not here.

### The Evaluator's spawn of `evorch eval run` (scope of pr17c)

`eval_start` (`crates/eval/src/evaluator/groups.rs`) launches one
`evorch eval run` child per sample and passes `--db`. 17c removes `--db` from
the CLI (ADR 0045 §10: the CLI never opens the configuration database), so the
spawn site and its test (`crates/eval/src/evaluator/tests/start.rs`) belong to
the scope `pr17c`; the rest of the eval crate does not. The child stays a CLI:
it connects to the core of the same configuration directory and the evaluation
runs there, so the group's completion is still the child's exit.

### The verification command runner (scope of pr17c)

`crates/eval/src/verify.rs` runs the optional `--verify` command of a replay.
17c routes `evorch eval run` through the core, where a cancelled or shut-down
job must also stop a verification that is running (ADR 0045 §10), so `run`
learns to take a cancel signal and to wait until the command's process group is
reaped. The file belongs to the scope `pr17c`; its only caller is
`crates/eval/src/runner.rs`.

## Stage 17c: `eval run`, `eval report` and `eval report --rejudge` in the core

The three commands are counted jobs of the core's `evaluation` area
(`crates/workbench-host/src/areas/evaluation/jobs.rs`). `evorch eval` parses
its command line, sends one command and follows the job; it never opens the
configuration database and `--db` is refused. `eval clean` stays outside the
core until 19b (see the allowlist note above).

| Contract | Where it is held | Where it is tested |
|---|---|---|
| A start answers at once and the work runs in a counted task that keeps the command's restart permit until the job settles; the host's busy decision sees a running evaluation | `jobs::Jobs::start_run` / `start_report` | `crates/workbench-host/tests/reads_suite/evaluation_jobs.rs` (a job held at its start, released by the test) |
| The same operation id with the same request is answered from the table, another request under the id is `Conflict`, a full table is `LimitExceeded`, and two jobs never use one output directory at once (`Busy`) | `jobs::Jobs` | `evaluation_jobs` |
| A client names directories by name under the evaluation root, never by path; the candidate overlay travels as text, is written to a private file and removed when the job ends; no host path is in a view or a failure message | `validate_target_name`, `jobs::prepare_run`, `jobs::Jobs::scrubber` | `evaluation_jobs`, protocol validation tests |
| The replay reads its thread from the database the core serves, and its providers and credentials are the core's own: the CLI sends no database, no configuration directory and no credential | `jobs::Jobs`, `JobParts` | `core_eval_cache` |
| Cancel ends a job `cancelled(requested)`, a stop of the host `cancelled(shutdown)`; a task that is dropped without an outcome is never a success. A job whose work panicked says `effect = unknown`; what a job left on disk is read from the directory when it settles | `jobs::Jobs::settle` | `evaluation_jobs` |
| A failed preflight ends the job `failed` with its evidence and the report in the output directory, and sends no inference | the runner (`eval::runner`), unchanged | `core_eval_cache::a_failed_preflight_through_the_core_reports_and_sends_no_inference` |
| **Cache contract.** A replay started through the core sends the provider exactly what the same replay always sent: the agent's second request extends the first (model, cache key, tool schema, prefix), the simulated user's requests are separate structured calls with a schema, and the job adds nothing to either | the runner, unchanged | `core_eval_cache::a_replay_started_through_the_core_keeps_the_sent_prefix_on_the_production_wire` (input-derived mock cache, `assert_append_only`) |
| The Evaluator's `eval_start` children are `evorch eval run` processes without `--db`; they connect to the core of the same configuration directory | `crates/eval/src/evaluator/groups.rs` | `crates/eval/src/evaluator/tests/start.rs` |
| The command line the CLI accepts, and the exit codes (0, 1, 3, 130) | `crates/evorch/src/evaluation.rs` | its unit tests, `crates/evorch/tests/evaluation_e2e.rs` |

Known limits, left for later stages:

- The bootstrap has no seam for the isolation of a replay, so the replay
  scenarios of `core_eval_cache` assemble the host the way the host's own tests
  do (the production `evaluation` area, tool isolation switched off), and the
  bootstrapped core is only checked for wiring (a job for an unknown thread
  fails with its reason). A replay through a real core process under the
  production sandbox is not tested end to end; the bootstrap is a central file.
- The core records a Unix-socket connection as `Surface::Cli` only when the client
  declares `LocalSurface::Cli` (`crates/evorch-core/src/unix.rs`); `evorch run`
  does (stage 17), `evorch eval` does not yet, so an `evorch eval` job is not
  yet recorded as `Surface::Cli` (ADR 0045 §6).
- A command larger than the frame limit fails before it is written; the CLI
  reports it as an unknown outcome rather than a refusal.

## Stage 16a-2: integration PR (renderer helper in the core)

This PR wires the places the later 16a-2 PRs fill. Nothing the product does
changes: the tool catalog, the capabilities and the start-up behaviour are the
same, and no helper process is started.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| Every query carries the provenance of its connection, validated on entry (`handle_query(session, query, &Provenance)`). A missing provenance is never read as a trusted UDS caller. The core's own health query uses a fixed internal human provenance (`core-health`) | `CommandHost::handle_query`, `dispatch_query`, `browser_query` and `artifacts_query` (which take it unused until the artifact API PR authorizes with it), `HostBackend::raw_request` | the existing query tests, now passing `local_desktop()` |
| The artifact store and the spawn ledger reach `AreaHandles`; the provider of `ArtifactPages` is `None`, so `inspect_artifact` is not offered | `areas::AreaHandles`, `ArtifactsArea::artifact_pages` | `core_renderer_cache` (tool array frozen across turns and free of `inspect_artifact`, both wire formats, input-derived cache) |
| The provider is installed after the areas are built and **before** start-up recovery resumes any run, so a restored run sees the same catalog from its first request | `Bootstrap` open in `crates/workbench-host/src/bootstrap/mod.rs` (`Areas::new`, then `set_artifact_pages`, then recovery) | the artifact API PR (the provider is `None` here) |
| The command service's own `HostRestartGate` (the same instance, a clone shares its state) reaches the areas as `AreaHandles::restart_gate`; an area watches it through `subscribe()` and `phase()`. No notification of its own, no change to `planned_exit.rs` | `AreaHandles::restart_gate`, filled from `CommandService::restart_gate()` in the bootstrap | the owner PR (restart observation) |
| Every UDS connection is handed to `renderer::route` (first frame and both stream halves) before it is read as a `ClientHello`; the leaf gives the halves back, so the control-plane handling goes on. A leaf that claims the connection keeps the halves and serves it. Runs in release too | `evorch-core/src/renderer.rs`, `unix::connection` | every UDS test (they all pass through it); the frame-delivery PR replaces the leaf |
| `evorch-renderer` is built with the CEF distribution beside `evorch-cef-helper` and the CEF files, in `libexec/evorch-gui-cef`, and the install check proves it is delivered and loadable. Nothing starts it | `flake.nix` (`evorch-gui-cef`, `evorch-with-cef`) | `nix build` (CI `nix-build`) |
| The fake helper `evorch-renderer-test-helper` serves `renderer-ipc` on stdio with a backend that renders nothing; it exists only with the feature `renderer-test-helper`, which the runtime test group enables | `evorch-core/tests/support/renderer_test_helper.rs` | the owner PR (owned spawn, fence, partial-failure tests use `CARGO_BIN_EXE_*` at run time) |

- `workbench-host` now depends on `renderer-ipc` and `browser`, not on
  `browser-cef`: the core links no CEF.
- `core_renderer_cache` is registered in `CACHE_CONTRACT_FILTER`. It does not
  need the helper feature, so the ordinary cache gate always runs it.
- Test split: the ordinary matrix runs everything except real CEF (fake helper,
  in-thread `renderer_ipc::serve_in_thread`); the `cef-e2e` job runs the ignored
  real-CEF tests of `evorch-renderer` (`real_helper.rs`).
- The scope `pr16a2` is in `scripts/feature-scopes.txt` and lists plan §2.2 path
  by path: the artifacts and browser leaves, the renderer crates, the UDS seam,
  `workbench-client`'s `transport.rs` and renderer files, and only the
  measurement and integration documents. The fixtures of
  `scripts/tests/test_check_central_files.sh` cover it, including the files it
  must refuse.
- `handle_query` changed its signature. A branch that calls it (17d-2,
  4b-d-3) adds `local_desktop()` (or the connection's provenance) as the third
  argument when it rebases.

### Stage 16a-2 F2: the artifact and renderer API (the provider becomes `Some`)

F2 turns the rows above that say "the provider is `None`" around:
`ArtifactsArea::artifact_pages` returns the core's `RuntimePages`, so
`inspect_artifact` is offered from the first request of every conversation
(`core_renderer_cache` asserts one occurrence per request and a frozen
catalog). The helper is still started lazily; catalog availability does not
depend on it.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| `ReadContent` is authorized by the thread and project the artifact is **stored** under (storage index, sidebar project root, meta file, digest), never by what the client states, and not by who owns a preview session. Any mismatch is `NotFound` | `ingress/namespaces/artifacts.rs` (`renderer_artifact_record`), `areas/artifacts.rs` (`verified_record`) | `evorch-core/tests/services_suite/renderer_artifacts.rs` |
| The Web surface gets `List` and `Get` metadata only. `ReadContent` (text included) and every renderer query, a capture reference through `GetRendererOperation` included, fail with one fixed `PermissionDenied`, before the artifact is looked up | `ingress/namespaces/{artifacts,browser}.rs` (`local_surface`) | `renderer_artifacts.rs`, `areas/browser/service/tests.rs` |
| `ReadContent` returns HTML and text only, as UTF-8 chunks; the byte offset and limit are validated and a chunk never ends inside a character. Image bodies are refused with `InvalidRequest` | `areas/artifacts/content.rs` | `content.rs` unit tests, `renderer_artifacts.rs` |
| No base64 DTO is public: `ReadRendererCapture`, `CaptureContent` and a base64 `ReadContent` do not decode | `workbench-protocol/src/namespaces/{artifacts,browser}` | `namespaces/browser/tests.rs`, protocol golden files |
| A capture is a PNG held privately by the owner (bounded by count and by bytes, reclaimed on its terms), fetched only through a reference the owner and the surface are authorized for. The runtime's `inspect_artifact` screenshot is unchanged | `areas/browser/service/operations.rs` | `areas/browser/service/tests.rs` |
| `ArtifactPages::open_artifact(key, html, &ArtifactRecord)` is a required method (F3 removed the default that called `open`): every implementation says what it does with the record. The core adapter keeps it, so the tab's `ArtifactRef` comes from the record whose ownership `inspect_artifact` already checked; the GUI adapter and the test pages open as before, with no change in behaviour. `ToolSpec` is untouched | `runtime/src/artifacts/inspect.rs`, `areas/browser/run_pages.rs` | `runtime/src/artifacts/tests/inspect.rs` (an overriding provider receives the verified record), `renderer_owner.rs` (the core adapter tags the run tab with its record, a plain `open` does not), `renderer_owner_cef.rs` (real CEF, 1024x768) |
| A detached preview session keeps the core up for the 30 s reconnect grace (`RetentionReason::RendererReconnectGrace`), after which the ordinary idle grace starts. It is not a `ConnectedClients` entry and not running work; a helper watcher never counts as work | `CommandHost::renderer_reconnect_grace`, `lifecycle/idle/renderer.rs`, `backend.rs` | `lifecycle/idle/renderer.rs` (virtual time) |

- HTML returned by `ReadContent` is the stored blob byte for byte: the inline
  `data:` URIs that capture put there are not touched.
- Follow-ups. **F3** is below. **Web**: whether the Web surface may later read
  bodies, captures or frames is open and belongs to the Web client plan; until
  then it is refused as above (metadata only), and that needs its own decision
  and threat model before it changes.

### Stage 16a-2 F3: the binary data plane (raw frames, image bodies, Capture PNGs)

Bodies do not travel as JSON. A client opens a second Unix-socket connection to
the core, which only says it is a data connection; the core answers with a
one-time channel id and nothing else flows until an authorized control
connection binds that id (two steps, control-bound). The bind happens with the
frame subscription token (frames), with an artifact reference (image body) or
with a Capture operation id (PNG). The data connection never decides what it
reads, and the receipt, events, snapshot and replay still carry no payload.

| Contract | Value / where |
|---|---|
| Authorization | the same owner, surface and client as the control command; Desktop and Cli only. A different client, a different surface, a used or expired token, a stale generation and a revoked lease are all one `PermissionDenied`. The Web surface is refused (metadata only) |
| Finite values | 8 frame subscriptions **in the whole core** (a place is held until the subscription's lease lets go, so a closing one still counts), and at most 4 on a tab whose frame is 4K at 30 fps or more (a tab that becomes 4K keeps its subscriptions and refuses only new ones: `Busy` with `AfterResync`; at the global limit `Busy` with `Never`); 8 unbound connections, 4 concurrent blob transfers, 30 s to bind, 5 s without progress; frame at most 3840x2160x4 bytes, image body 8 MiB, Capture 16 MiB. Checked before any payload is allocated |
| Bind deadline and bound transfers | the 30 s is the deadline for accepting a **new** binding on an unbound connection. A transfer that is already bound is not cut at 30 s: it ends by the 5 s no-progress cut (the socket is closed without an error record), by revocation (control connection or lease ended, tab or observer gone) or when it completes, and then its frame, blob and Capture bytes are released from the store and from the 64 MiB Capture budget. A revoked Capture keeps its budget until the last transfer holding its bytes lets go |
| Frames | the helper's frame is read once into one shared allocation; every subscriber's sender writes that one allocation in 64 KiB chunks. A slow reader skips to the latest frame by sequence, and a reader that stops is cut after the no-progress time. The helper's acknowledgment does not wait for any client |
| Image bodies | read by the stored artifact's thread and project (never by a client's claim), checked as a regular file with the recorded size and digest, then sent byte for byte. They need no helper |
| Teardown | unsubscribe, observer revoke, tab close, control disconnect (image transfers included: they are tied to the connection that bound them), helper crash and restart all drop the lease: the sender stops, the socket closes and the frame or blob is released |
| Idle | a data connection is not a connected client and does not extend the idle grace; the 30 s preview grace is unchanged |
| Client | `workbench_client::renderer::DataChannel` (bounded reassembly, cancel, no payload in errors) |
| Cache | the tool catalog is unchanged by any of this; `core_renderer_cache` drives data traffic inside its scenarios and asserts the wire prefix |

Measurements and the design they decided (shared allocation, 64 KiB, the
limits above) are in `docs/dev/renderer-measurement.md` section 8. Remaining for
F4: the restart integration test that execs the production binary (the
catalog-toggle tests here do not replace it) and the remaining integration
fixes. The Web decision stays with the Web client plan.

## Stage 16b PR B: the renderer preview screen (`core_client` browser feature)

The browser feature (`crates/gui/src/core_client/features/browser.rs` and
`browser/`) shows an artifact's preview from the core's renderer. It owns no
helper process and no CEF; the old `html_preview.rs` only served as the
reference for what the screen shows. Agent browser observation (PR O) is not
part of it.

Flow: `open_preview(ArtifactRef)` (called by the artifacts feature) only queues
the reference; a later `render` creates the session once, sends `OpenPreview`,
queries the operation, subscribes to the tab's frames (`SubscribeRendererFrames`,
then `start_data(DataSource::Frames)`), turns streaming on and shows the latest
frame as a texture. `Capture` results are taken with `DataSource::Capture` and
decoded on one background thread.

| Contract | Behaviour |
|---|---|
| `Accepted` | never a result. The operation is read with `GetRendererOperation` until `Completed`, `Failed` or `Cancelled`; an `OperationChanged` event or a reset asks again, nothing polls on a timer |
| Unknown outcome | a command whose reply was lost is not sent again. A resolved reply for the same tag continues it; otherwise it ends as unknown after 30 s. An unknown `OpenPreview` is settled through `ListRendererTabs`, never by a resend |
| Busy | repeated only for `Busy` with `RetryAdvice::SameRequest`, at most 3 times, with growing delays; `Never` and `AfterResync` wait for the user (after the tab list is read again) |
| Frames | the BGRA frame is checked (size 1..=3840x2160, stride, length) and converted on the GUI thread, one per tab per render; the shared slot holds one frame per tab, so a slow render drops the older ones. A frame of another core epoch, generation or tab is not shown |
| Input | egui events become `Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`, `Input.imeSetComposition` and `Input.insertText` (all in the renderer's CDP allowlist). Coordinates are the area's points scaled to the page's CSS size, so display density and resizes do not move the pointer. Moves, wheel steps and resizes are merged; the queue is bounded (128, plus a reserve for releases) and a dropped press drops its release. One request per tab is in flight at a time, so a release never overtakes its press. While an IME composition is active, keys and the committing Enter are withheld; losing focus releases what is held |
| Results | notices (64 lines of at most 512 characters), inspection output (32 KiB) and Capture images (the 3840x2160 decode limit, 16 MiB body) are bounded. A Capture's blob slot is cancelled as soon as its bytes are taken |
| Discarding | a reset or a lost preview drops the frame texture and the Capture image (decoded or decoding); a cancelled or failed Capture drops its image; a stopped or failed stream drops the frame texture only, and a shown Capture image stays until the next Capture, a reset or the preview's end |
| Capture | one at a time per preview (the button is disabled and a queued second request is dropped), so a data tag is never overwritten and its blob slot is always cancelled. The decode runs on at most 2 threads; a thread counts until it really ends, also when its job was dropped, and a Capture that finds none free is refused with a message |
| Resize | the same size is not sent again after it failed or ended unknown, also across a re-sync of the same tab (a different wished size, a reopen or a retry lifts it; going back to a size that failed is a new wish); a new size is the next try, at most once in 100 ms |
| Held keys | a key repeat is a repeat of an accepted press, never a new press that may be dropped; at most 24 keys are held at once so every release fits in the reserve, which a new press never uses (pointer motion is given up instead) |
| Operations during a reconnect | a pending operation of a preview is not asked about, and nothing new is sent for it, before the session is back (a detached session refuses it); the Resume goes first and the operations are asked again afterwards |
| Reconnect | the GUI reconnects to the core automatically (#868); the manual **Reconnect** action is in the connection status's right-click menu, not a permanent button. Once the connection is back, within the same core epoch the tab is found again with `ListRendererTabs`; when the session is detached it is resumed (`ResumeRendererSession`) inside the 30 s grace, counted by the client from the first loss. After the grace, a core restart or a helper crash the preview is `Lost`: reconnecting does not reopen it. Use **Open** on its conversation artifact card (#880) to start a new HTML preview; nothing is reopened or replayed by itself |

Hidden areas (Stage 16b PR I2 hooks): `Feature::maintain` runs on every composition pass and on the
minimized logic tick, with the area's `Visibility`. While the area is not visible (collapsed,
minimized or unavailable) the feature marks its previews as not shown and runs the drive step
without a texture context: `stop_stream` cancels the data connection, drops the frame texture
and queues the unsubscribe and streaming-off commands, and nothing new is subscribed until the
area is drawn again (then the next render subscribes after the short cooldown). Frames and a
received Capture are neither decoded nor uploaded while hidden (there is no texture context);
the inbox slot keeps at most one frame per tab. `Feature::disconnected` (no context) drops the
frame texture, the Capture image and the stream state at once and forgets the data tags; the
operations are settled by `reset` when a session is back. `selection_changed` is not used: the
previews belong to artifacts the user opened, not to the selected project or thread.

## Stage 16b PR V: the GUI side joined (artifacts and preview reachable, exit and kill, native measurement)

PR V is an integration PR (branch `feat/integration-16b-v`). It joins A (artifacts),
B (browser preview) and the I2 hooks in the `core_client` page, proves the path
against the real helper, and measures the interval up to the GPU upload.

**Reachability.** A conversation row has two buttons, `Artifacts` and `Preview`.
Both call `Features::reveal`, which opens the section and pins it: `Pins.reveal` is the
open request, `Pins.pinned` holds at most two sections that are drawn first in the
column, so a section the user asked for is on screen even when the column is long.
`open_preview` (called by the artifact list) opens and pins the Browser section. The
feature column is 60 % of the window high (420..1100 points). A reveal also jumps every
scroll area around the section to its header once (`scroll_to_rect_animation` without
animation, at the pass that spends the request; an animated scroll or a fixed offset chased the
layout while the section opened). A test scrolls the column away first and checks that the
header is in view after the request. A page whose core has no browser capability refuses a preview with a status
message instead of waiting.

**Exit and kill contract (superseded for the desktop preview).** The desktop preview no longer
opens tabs in the core's renderer: the window runs its pages in a helper it owns
(`crates/gui/src/core_client/local_preview*`), so there is no `ClientPreview` tab of a window to
release, and the `preview_cef` exit and kill scenarios were replaced by the independence tests in
`docs/dev/browser.md`. The text below describes the earlier behaviour that the core still supports.

The GUI releases only what it owns: its own subscriptions
and the preview tabs it opened itself (`ClientPreview` tabs). `Feature::release()`
(default: nothing) returns the commands; the browser feature returns `CloseRendererTab`
for its own tabs only. `connection.rs::release_own()` runs on `Action::Shutdown` or a
closed queue (a clean exit). A kill sends nothing: the connection just ends, and the
core keeps the tab for its 30 s grace so the same client can resume it. A run's tab,
another client's tab and the helper are never touched by either path
(`crates/evorch-core/tests/renderer_client_exit.rs` with the fake helper, and the
real-helper `preview_cef` test).

**Coexistence with the old GUI owner.** The legacy `browser_cef::CefRuntime` (in the
old GUI process) and the core's helper run side by side with separate cache
directories, and the whole process tree has no listening TCP/UDP socket
(`evorch-renderer/tests/real_helper.rs`, `#[ignore]`, real CEF, run by the cef-e2e job).

**Texture limit.** Before this PR a 4K preview panicked egui on a device whose
`max_texture_side` is below 3840. The preview area is 16:9 (1280 wide gives 1280x720)
and is clamped to the device limit; `Picture::show` refuses a larger picture. A
failed resize is retried only by an explicit "Retry resize" button (removed in #1205).

**Tests added.** gui lib: `maintenance_tests` (reveal, refusal status, buttons),
`browser/tests` (release names only own tabs, retry button), `data/tests` (frame
counters `DataStats`). Real helper (CI cef-e2e, new step "Core-client page through real
CEF", `#[ignore]`): `core-client-e2e/tests/preview_cef.rs` runs conversation →
`Artifacts` → artifact list → body → `Open preview` → frames as a texture → `Inspect` →
DOM result (the widgets are activated by keyboard, focus and Enter: the page lays out
again while the core's answers arrive, and a pointer click that meets a widget which moved in the
frame that handles it is not counted by egui, which made this test hang about once in four runs
under a CPU limit; the cause was found with `scripts/reproduce-under-limits.sh`), and the exit / kill scenarios with a run-owned tab and a bystander window.
`display_measure.rs` is a manual measurement (`#[ignore]`, asserts only that frames
arrive; see `docs/dev/renderer-measurement.md` §10). No fixed sleep, timeout or wall-clock
threshold runs in shared CI.

**Central and integration files changed** (`scripts/check-central-files.sh --scope integration`
lists the first five):

| File | Why |
|---|---|
| `crates/gui/src/core_client/mod.rs` | `features_height`, the refusal without browser capability, the conversation buttons that call `reveal` |
| `crates/gui/src/core_client/features/mod.rs` | `Feature::release`, `Features::{reveal, is_shown, release_commands, data_stats}`, `Pins` |
| `crates/core-client-e2e/Cargo.toml`, `Cargo.lock` | dev-dependencies of the measurement (`egui-wgpu`, tokio `time`) |
| `.github/workflows/ci.yml` | the new cef-e2e step for `preview_cef` |
| `crates/gui/src/core_client/connection.rs` (integration-owned, not in the central list) | `release_own()` on a clean exit |
| A and B files edited by the integration owner: `features/browser.rs`, `browser/view.rs`, `browser/frame.rs`, `features/data.rs`, `artifacts/tests.rs`, `browser/tests.rs` | `release()`, the 16:9 clamp and retry button, `Picture::show` guard, the counters, the `Pins` field in tests, and the allocator probe's `realloc` accounting (S4) |
| `.config/nextest.toml` | `measure` profile (30-minute runner timeout for the soak) |

**Boundary to stages 19 and 20.** This PR does not remove an old GUI owner. The legacy
in-process CEF, the old browser panels and their command paths stay until stage 19
and stage 20 remove them; PR V only shows that they and the core's helper can run side
by side and that the new page reaches the core through the client (the
`check-core-client-refs.sh` baseline did not grow: the page never reaches the runtime
or storage directly). Native-window display measurement (swapchain, vblank,
compositor) and other operating systems are also not part of this stage.

**Open findings (not fixed here; the core side is outside this scope).**
1. `Busy: renderer private resource budget is full` appears when lifecycle rounds are
   run 2 s apart (round 5, on the stream start after "close → open again"); never with
   25 s between rounds. The hypothesis "64 operations per minute" is not confirmed (400
   resizes in 64 s were not refused). A counter in the core is needed to tell the
   candidates apart (`MAX_RENDERER_OPERATIONS = 64` held for `RESULT_TTL = 60 s`,
   sessions, the closed-tab high-water in `areas/browser/budget.rs`).
2. Several previews opened in one pass are refused (`Busy`) for the last ones. The
   feature retries only `RetryAdvice::SameRequest`; the harness opens one at a time.
3. Preview tabs are titled `artifact-<id>`, not by the artifact's title (UX follow-up).
4. The resize retry button is covered by a unit test only; the e2e could not provoke a
   resize refusal.

## Stage 17d-2: `maintenance backfill-events` in the core (reindex is 17d-3)

`evorch maintenance backfill-events` is a task of the core's `maintenance` area
(17d-1). It parses its command line (`crates/evorch/src/backfill.rs`), starts one
operation and follows it (`crates/evorch/src/online_maintenance.rs`); it never
opens the configuration database, and `--db` is refused like it is for `eval`.
`--user-config` names the configuration whose core runs it. The shared client
(`cli/core_client.rs`) now also holds what `eval` and `backfill-events` both
need (operation ids, reading an operation, printing the finish and the exit
code), and `evaluation.rs` uses it.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| An operation remembers the client that started it, from the connection and never from the request. When that client's last connection ends (an interrupt, a kill, a lost connection) the operation is cancelled like a requested cancel, at its next batch boundary, and a batch already in the writer commits first. No other client's operation is touched. A departure notice names the epoch of the client's connections that ended (`ConnectionEpoch`, #677) and the operation records the epoch it was accepted in, so a notice that reaches the area late, after the client connected again and started something, stops nothing newer | `MaintenanceArea::stop_on_disconnect`, `Running::owner`, `connections::ConnectionEpoch` | `crates/workbench-host/tests/host_maintenance_suite/maintenance_online.rs` (a notice held up past a reconnect stops neither a newer operation nor, wrongly, an older one), `crates/core-client-e2e/tests/maintenance_cli.rs` (CLI processes killed by SIGKILL and SIGINT against a core served over the Unix socket: one with the area held by a seam, one over the host `BootstrappedHost::open` builds, which is the production composition without a seam; the `evorch-core` binary itself is not started for maintenance, and the CLI process runs the CLI's own argument parser and `backfill`, not its `main`, because the core is found by a test socket) |
| The CLI loops bounded operations (`--batch-rows` per batch, at most 10 million rows per operation) until nothing is left, `--max-rows` is spent or no progress is made | `online_maintenance::backfill` | `maintenance_cli` |
| stderr gets a bounded number of progress lines (one for each of the first 16 batches, then one each time the batch count has doubled, and the last state of each bounded operation, which covers up to 10 million rows; a line states the totals so far, so a run prints about 16 + log2(batches) lines plus one for each further operation, never one per batch), stdout the JSON summary `{converted, undecodable, batches, reattributed, remaining}` exactly as the offline command printed it (`converted` counts the rows that could not be decoded too, as before; `undecodable` says how many of them); a failed task ends with exit code 1 | `online_maintenance::backfill`, `core_client::finish` | `maintenance_cli`, `crates/evorch-offline/tests/maintenance_e2e.rs` |

- `BackfillProgress` of the storage crate and the protocol's
  `MaintenanceProgress::BackfillEvents` gain `undecodable`, so the summary keeps
  its shape.
- The integration PR (#674) added the evorch dev-dependency of
  `core-client-e2e`, the `online_maintenance` export and the scope.
- **`reindex-threads` is not part of 17d-2.** It became a core task in 17d-3
  (below).

## Stage 17d-3: `reindex-threads` in the core

`evorch reindex-threads` is a task of the same `maintenance` area, started and
followed like `backfill-events` (`crates/evorch/src/reindex_threads.rs` parses
the command line and builds the `MaintenanceTask::ReindexThreads`;
`online_maintenance::reindex` and `execute_reindex` run it;
`cli/reindex.rs` prints the end). The CLI never opens the database. `--db` is
refused with a message naming `--user-config`, which names the configuration
whose core runs the reindex.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| Registering a request is bounded, and the writer is free between its steps. The request row is created as `registering`; its targets are frozen in batches by a window of 256 runs in primary-key order (resumed by the last run id, so a batch reads one window whatever the table size), each batch a short transaction; the policy gaps of a disabled or paused index are closed for the registration's own targets only, in windows of 256 targets examined (a keyset by run id over its own targets; the budget counts the rows examined, pending or not, so a window costs the same wherever it is and whatever else is pending); a last short transaction makes it `pending`, and it does constant work: it reads no target (the capacity policy is read before it, and what the gap batches closed ends `completed_with_gaps` by a primary-key update). Terminalizing a published request belongs to its owner alone (the index owner's step, or the transaction that stops it): a registration never terminalizes, or closes the targets of, another request, so a request left behind by an interrupted registration is reclaimed by the owner, never by the next registration (a limit until 19a: an old GUI sweep may cancel a registration driven by the core). Each step is its own writer command (`StorageHandle::{begin,advance,abort}_thread_index_registration`), so other writes, a stop and a cancel are served between two steps. A `registering` request is not observable (status, settling, gap closing and work selection look only at `pending`), an unfinished one is made `cancelled` (`abort`, or the sweep when the index job starts for a database, which spares the registrations this process still drives; creating a registration and marking it live exclude the sweep, so a registration committed a moment ago is never taken for a dead one), and the targets it froze follow a generation bump made by another registration, so they do not turn into gaps | `crates/storage/src/writer/index/requests.rs`, `registration.rs`, `work.rs` | `crates/storage/src/writer/index/tests.rs` (window cost counted by targets examined, policy-gap batches and replan, own-request-only gap closing, publish cost independent of the target count beside a pending request, sweep exclusion, stop between steps, start-up sweep) |
| The core's area registers the request stepwise and drives it as the foreground owner of the index, one pass per step, looking at a stop or a cancel before each registration step and each pass. An operation that ends early aborts an unfinished registration, or leaves a published request `pending` and gives the lease back, so the next reindex (or the index's own worker) takes the rest. Reindexes do not exclude one another (only a backfill answers `busy`): a second one is `accepted` (`Delegated`) while another owner holds the lease, and with `--wait` it waits for the index to wake | `MaintenanceArea` (`areas/maintenance.rs`, `areas/maintenance/reindex.rs`) | `crates/workbench-host/tests/host_maintenance_suite/maintenance_online.rs` (including a reindex beside another one), `maintenance_cli` (two CLI processes) |
| An operation remembers the client that started it and is cancelled, at its next step, when that client's last connection ends (ADR 0045 §10). Another client's operation, and a client that started nothing, are not touched | `MaintenanceArea::stop_on_disconnect` (as for a backfill) | `crates/core-client-e2e/tests/maintenance_cli.rs`: CLI processes killed by SIGKILL and SIGINT while the area is held by a seam; the client that stays then reindexes the threads the stopped one left |
| stdout is the JSON result the offline command printed (`accepted`, `completed`, `completed_with_gaps`, `failed`); `failed` ends with exit code 1 after the print. A reindex that could not run at all (no core, a lost connection, a refusal) also prints a `failed` result, so a script reading stdout sees one shape. A reindex that was stopped, or cancelled by another owner, leaves no result: it is said on stderr with exit code 1. stderr gets throttled progress lines (the `ProgressLines` of 17d-2), each with the request id and its totals | `cli/reindex.rs`, `online_maintenance::reindex` | `maintenance_cli` (a held core and the production composition `BootstrappedHost::open` builds), `crates/evorch/src/reindex_threads/tests.rs` |

- The protocol gains `MaintenanceTask::ReindexThreads`, `MaintenanceProgress::ReindexThreads`
  and the result types (`ReindexResult`, `ReindexSummary`, `ReindexFailure`,
  `ReindexGap`), which serialize as the storage's own result does; the golden file
  of the area holds them.
- The `--db` of `inspect` and of the offline maintenance commands stays (17e).
- 17d-3 is part of the main-recorded maintenance work; it is not a new
  prerequisite PR for 19a.

## Before 17d-3: resident thread-index owner in the core

This independent integration PR starts from main, before #683 (17d-3). It moves
index-owner lifecycle responsibility into the production core bootstrap; it does
not change reindex registration or route the CLI through maintenance tasks.

| Contract | Implementation / verification |
| --- | --- |
| Activated core owns one resident index worker; lease contention retries at heartbeat and only a live holder steps | Bootstrap thread-index guard; restart and exact-expiry writer-event tests |
| Restart leftovers and targets closed by retention settle without a new registration | Production bootstrap and actual `reclaim_step` tests |
| Shutdown/planned exit release the index lease before the storage barrier; no later index step | Shutdown guard; planned StopRequested and barrier tests |
| Published pending requests with pending targets prevent idle exit, passive indexing does not | `has_pending_reindex`, host busy policy, `RetentionReason::PendingReindex` (`pending_reindex`) |
| Legacy GUI and core coexist until 19a under one fenced DB lease | Separate-process IPC test using the legacy GUI storage-owner API (no CEF) |

The existing `cli` lease kind is reused with unique core owner IDs because v27
allows only `gui`/`cli`. A distinct kind is a follow-up; no migration is added.
With the core holding the lease, non-wait `reindex-threads` now returns `accepted`,
as specified in ADR 0041 R5; `--wait` still waits for terminal results. The core is
the explicit resident process allowed by ADR 0045, not a hidden index daemon.
Owner step/finalization boundedness and #683 registration changes remain outside
this predecessor.

## 17–19a plan and later work

Decision sources:

- `question-41eda9b4579b24b09e86a96a7e751928`
- `question-0d0be08211df9f38f725636e5a62affa`

The 17 CLI migration has no dependency on 5b-R. Until 5b-R provides CLI
continuity, PR B rejects a restart before admission/capture, with a reason, when
there is an active CLI invocation. The rejection and invocation admission are
serialized; the management CLI connection itself is not an active invocation.
This is the provisional behavior selected in
`question-0d0be08211df9f38f725636e5a62affa`.


### Reading a lost GUI-core connection

A lost connection is explained in two kinds of log file, side by side, in
`$XDG_STATE_HOME/evorch/logs/` (`~/.local/state/evorch/logs/` without
`XDG_STATE_HOME`). Every process writes its own file, `gui-<pid>.log` and
`core-<pid>.log`, so processes never rotate each other's file. A file is capped at
8 MiB and rotates to `<name>-<pid>.log.1`; at start-up the files of exited
processes are pruned to the newest eight per name. Lines are written by a thread
of their own: logging queues a line without waiting for the disk, and a full queue
(1024 lines) drops lines and says how many were dropped. They are not part of the
event store, so `evorch inspect` does not show them; they are written with no
store access, which matters exactly when the store is what is slow.

Only the targets that explain a connection are saved (a log file outlives the
process, and other crates log what they were given, such as an external checker's
stderr, which can hold credentials): the core's `evorch_core::connection_log`,
`evorch_core::lifecycle`, and `evorch_core::logging`; the GUI's
`gui::core_client::connection` and `gui::core_client::disconnect_log`; and
`workbench_client`. For why a client lost its stream the core also saves
`workbench_host::projection` (`INFO`), and the `WARN` lines of
`workbench_host::subscriptions`, `event_bus::bus` and
`evorch_core::backend::endpoint`; no other module of those crates is saved.
`RUST_LOG` still controls the GUI's stderr, not the files.

- `gui-<pid>.log`: `lost the connection to the core` (a `WARN` with the client's
  `TransportError`, the length of the session, and how often the connection was
  lost in this episode); the stage the recovery reached (`stage=` `session`,
  `live-core`, `auto-reconnect`, `connect-or-start`, `subscribe`, `snapshot`,
  `session-open`) with `since_loss_ms`, the reconnects to a live core
  (`live_attempt`) and the crash-budget attempts in the window; and, from the
  client library, the socket error (`core socket I/O failed`, with the
  `io::ErrorKind` and OS error) or `the peer ended the stream (end of file)`.
  When the core ends the subscription (`ended_by=`, with `ResyncRequired`), the line also
  has `ended_epoch=`, the epoch of the cursor of that notice. After an epoch change the
  client library reports the last cursor it had seen, so this is the epoch the stream belonged
  to: it equals `previous_epoch` of the one `core-<pid>.log` line that says why, and
  the two lines are ordered by their timestamps (the core line first).
- `core-<pid>.log`: per connection (`conn=N`), `connection accepted`,
  `handshake accepted` (a digest of the client instance id, never the id), and the end: the task that ended
  first (`role="reader"` / `"writer"`) with its I/O error, `connection closed`
  with `elapsed_ms` and `core_stopping`, `connection ended without a result` when
  the handler panicked or was cancelled (same `conn=N`), `connection limit
  reached` when a 64th connection is dropped, and handler panics.
- `core-<pid>.log`, why a stream ended (`ResyncRequired`): each change of the
  projection epoch is one `workbench_host::projection` line with `event="epoch_changed"`,
  the time, `previous_epoch` and `epoch` (the epoch the GUI sees in its cursors),
  `subscribers`, `snapshots` and `replay_events` dropped, and a `reason`:
  `BusLagged` or `ApprovalLagged` (`dropped` = events not read), `RefreshFailed` or
  `BodiesFailed` (`error_code`), `BodiesRewritten`, `Removed` (counts
  `threads_gone`, `threads_moved`, `runs_gone`, `questions_gone`, `approvals_gone`,
  `receipts_gone`) or `Explicit`. Every field is always present, with `0` or `none`
  when it does not apply, and the line holds no subject id, text or error
  message. A question whose target changed ends only the scopes that stop
  seeing it (`ResyncRequired: CursorTooOld`): that is `event="scope_revoked"` with
  `reason="QuestionScopeLost"` and no epoch change, so count epoch changes by
  `event="epoch_changed"` alone. A slow subscriber
  (`workbench_host::subscriptions`) and a lagging bus receiver (`event_bus::bus`) log their own `WARN` lines, and a failed
  republish of the endpoint record logs the `io::ErrorKind`. These lines say what
  the current core did; they explain no earlier epoch change.

Reconnect pacing: the GUI keeps reconnecting without user input, including after
connection/start failures, compatibility mismatches and exhausted start budgets.
The first retry is immediate, then waits are 1, 2, 4, 8, 16 and at most 30 seconds;
a session lasting at least 60 seconds resets the pace. In-session resync is
immediate on the same client; subscribe/snapshot failures use that retry pace.
Only the initial attempt, an abnormal loss allowed by the GUI's 3-in-5-minutes
allowance, and explicit Reconnect may start a core, always subject to the shared
launcher crash budget. After a failed start, an exhausted allowance, orderly
shutdown or expired planned-successor wait, recovery is connect-only. Elapsing
the budget window does not allow starts again: only an opened session or manual
Reconnect does. Planned restarts still wait for their successor first. A
compatibility mismatch is retried connect-only so an externally updated core can
recover; this can add handshake info/warn logs every 30 seconds until repaired.
A core that answers the post-loss probe Ready with an epoch its endpoint record does
not hold yet (the core rewrites the record just after its projection invalidates) is
alive, not missing: the GUI asks again connect-only on the same pace without spending
an automatic attempt, never attaches on the mismatch, and logs
`event="endpoint-record-behind"` with both epochs.
The footer has no permanent Reconnect button: right-click its connection status.
Failure details are hover-only, retained through retries and cleared when a
session opens. Commands are never replayed; only uncertain receipts are queried.
A new projection (reconnect/resync) rereads the selected thread's first history
page once, including when its previous read was refused offline or by a full
client queue.

Current migration status and 19a boundary:

| Work | Status / 19a handling |
|---|---|
| 17 ordinary CLI | Complete in PR B (#780, merge `4e053793`): the normal CLI is a core client; `--db`, `--web-tools-enabled` and `--run-js-enabled` are removed, and restart is refused with a reason while a CLI invocation is active |
| 17c eval | Main-recorded core path; regression check only |
| 17d maintenance | Main-recorded backfill and reindex core paths; no reimplementation PR before 19a |
| 17e offline / inspect / benchmark boundary | Merged; regression check only |
| 18a idle | Base is main-recorded; add only invocation retention/status differences |
| 18b crash / reconnect | Complete in PR C (#779, merge `a0d21082`): only abnormal-exit evidence consumes the shared budget, capped at 3 in 5 minutes; the GUI reconnects by restarting within budget (parent decision: `question-182c5ee382012a1f6bf339e9ee339bf9`) |
| 19a | Complete in PR D (#782, merge `e61a5629`), after A–C. An argument-free launch is a core client; embedded mode requires `--legacy-embedded` or `--demo`. The GUI package includes `evorch-core`. Management update screens cover project registration/rename, allowed directories, provider add/edit and Agent web tools. SetThreadExtraReadDirs remains unsupported and is labelled as such |

PR A combines the old public-restart work and the T1–T4 product/native checks
into one PR. It includes the one-restart product-to-successor check; CEF and
two consecutive restarts remain in F4-E. PR B is the ordinary CLI core-client
migration and does not wait for 5b-R. PR C completes shared crash budgeting and
reconnection. PR D makes the core-client GUI the default. Read-only GUI parity
does not gate 19a; false or misleading status remains in scope.

The following are later work, not placeholders to register ahead of their
implementation:

| Follow-up | Boundary |
|---|---|
| **5b-R / CLI continuity** | After 19a, replace the temporary active-invocation restart refusal before offering CLI continuity across restart |
| **F4-E** | After 19a: CEF restart and two consecutive restarts; recommended before 20 |
| **O-V2** | After 19a: integrated real-browser/GUI agent observation |
| **O-V3** | After O-V2 and the basic restart check: observation plus Stop/restart/cache |
| **A** | After 19a: remove the old embedded GUI (`--legacy-embedded`) and GUI-only verification infrastructure |
| **C0** | After A: separate responsibilities other than ownership without changing behavior |
| **20 (C)** | After C0: remove old ownership such as owners.db, claim and shared_feed; this resolves the delayed persistence of Stop. Done in #866; see [更新・停止・切り替え手順（restart / clean stop / protocol v5）](#更新停止切り替え手順restart--clean-stop--protocol-v5) for the cutover procedure |
| **19b-G (B)** | After 20: remove GUI internal-crate dependencies; although it has no technical dependency on C, its broad GUI/protocol changes follow C to avoid collisions with parallel lanes |
| **19b-C (D)** | After 19b-G: zero the full internal-dependency allowlist, including CLI |
| **Q1/Q2 GUI and read-only parity** | After 19a; management recovery remains available through the admin CLI |
| **SetThreadExtraReadDirs screen** | Deferred by 19a; the GUI marks the operation unsupported |
| **CLI crash-continuity integration test** | Crash a core with a CLI run active and verify that the run is not revived |
| **Packaged GUI/CLI sharing smoke** | With the distribution actually installed, verify the GUI and CLI share the same core |
| **Restart preflight observation change (PR A, #781 S3)** | Some requests can end as `Cancelled` if the observed state changes inside preflight; this is the safe-side behavior, with follow-up still needed |
| **Read current Agent web-tool setting** | Add a way for clients to obtain the current value from the core |

## 更新・停止・切り替え手順（restart / clean stop / protocol v5）

### 1. planned restart（target 設定・待ち診断・`--interrupt-on-timeout`）

- **target の設定（`config.toml`）**:
  - コアのユーザー設定ファイルに追記する。`evorch-core --config-dir DIR` で起動した場合は `DIR/config.toml`、指定がなければ `$XDG_CONFIG_HOME/evorch/config.toml`（未設定時は `~/.config/evorch/config.toml`）。既存の内容は置き換えず、次のような target 定義を追加する。`nix` は選択時に表示・指定する ID。
    ```toml
    [core.restart.targets.nix]
    argv = ["/run/current-system/sw/bin/nix", "build", "--no-link", "--print-out-paths", "path:/absolute/trusted/source#evorch-core"]
    result_suffix = "bin/evorch-core"
    resolve_timeout_secs = 300
    ```
    NixOS 以外では `argv[0]` を Nix の実在する絶対パスに、`path:` を信頼できる flake のソースパスに置き換える。`path:` のソース木に credentials や未追跡の私有ファイルを含めない。target 定義はユーザー層に置く（プロジェクト設定からは設定できない）。
  - `[core.restart]` に `timeout_secs`（`1..=3600`、既定 `300`）を置き、`[core.restart.targets.<id>]`（最大 32 件、`[A-Za-z0-9_-]{1,64}`）に target を定義する。`current` は起動時の実行 ELF を指す予約 ID で、未指定時は `current` が選ばれる。`core.restart.targets` は、同じ OS ユーザーであることを core が検証したローカル接続（Unix socket）の Desktop 設定画面の設定ファイル全文の保存、またはコア稼働環境の設定ファイルの直接編集で変更できる。Web（loopback・Tailscale Serve を含む）と未検証の接続からの設定保存では変更できない（権限エラー）。保存しても再起動は実行・承認されず、target 一覧は準備時に再取得される。
  - 再起動 target の一覧取得・準備時にこの設定を読み直すため、編集後に core 自体を再起動する必要はない。変更後は target 一覧を再取得する。取得済み一覧の後で設定が変わった要求は拒否されるので、新しい一覧から選び直す。
  - 各 target は **固定 `path`** または **コマンド解決（`argv`・`result_suffix`・`resolve_timeout_secs`）** のどちらか一方のみを指定する（排他）。
    - 固定 `path`: UTF-8 絶対パス（4096 B 以内）。
    - コマンド解決: `argv`（1..=64 要素、計 16 KiB 以内、`argv[0]` は絶対実行パス）、`result_suffix`（出力ディレクトリ配下の通常の相対パス、例: `bin/evorch-core`）、`resolve_timeout_secs`（`1..=3600`、安全点待ち時間とは別枠）。
  - **command resolver の前提**: `argv[0]` を shell 解釈・`PATH` 検索なしで直接実行し、`cwd=/`・`stdin=/dev/null`・`LANG=C`・コア環境の `HOME` / `TMPDIR` / `NIX_SSL_CERT_FILE` のみを引き継ぐ（`NIX_CONFIG` / `NIX_REMOTE` / 認証情報 / agent socket 等は渡さない）。stdout は 1 件の UTF-8 絶対ディレクトリ（4096 B 以内 + 任意 LF）、stderr 上限 256 KiB（非保持）を要求し、`result_suffix` と解決後 ELF がその出力ディレクトリ配下にあることを検証する。**sandbox agent が書き込める場所を restart target や出力先にしない（`/nix/store` 等の不変パスを使う）。**
- **Update targets (update and restart, core side)**:
  - A third target shape builds a whole GUI output for "update and restart": `argv` (same rules as the command resolver, with at most one element that is exactly `{out_link}`), `gui_suffix`, `core_suffix` (plain relative paths below the output directory) and `resolve_timeout_secs`. `[core.restart] update_hold_secs` (`1..=3600`, default `300`) is how long the GUI keeps its launch guard after a failed attempt.
    ```toml
    [core.restart.targets.nix-flake]
    argv = ["/run/current-system/sw/bin/nix", "--extra-experimental-features", "nix-command flakes", "build", "--out-link", "{out_link}", "--print-out-paths", "github:turtton/evorch#evorch-gui-cef"]
    gui_suffix = "bin/evorch-gui-cef"
    core_suffix = "libexec/evorch-gui-cef/evorch-core"
    resolve_timeout_secs = 3600
    ```
  - An update target is never a restart target: it is not listed by the restart target list, and a restart request that names it is refused as `TargetChanged`. It is read from the file on every list and every Prepare, so a target saved after the core started is usable without a core restart. The same save rules as any restart target apply (verified local connection only).
  - Prepare (`LifecycleCommand::Update`, protocol version 35) is answered only to a verified local connection of the same OS user whose own hello declared `local_surface = desktop`; an omitted declaration is refused even though the ingress reads it as the desktop. The refusal is made before the resolver is started.
  - The core replaces `{out_link}` with a per-Prepare path `<config dir>/update/links/<target>-<uuid>`, runs the resolver, canonicalizes its output, and requires the GUI and core entries to pass the `CoreBinary::explicit` rules below that root. It probes the new core with `--describe-handoff` (the core's ELF may live outside the root) and refuses an output whose platform differs or whose schema range does not contain the running schema. A newer schema maximum is reported as `schema_upgrade`; a different protocol version is not a reason to refuse.
  - One slot per core: a build belongs to the core and is cancelled (resolver killed and reaped) when its request is dropped or the core shuts down, and the slot stays `Busy` until that is confirmed. A prepared output belongs to its connection and is released with it. The core removes the link of a failed or cancelled build, never one it already handed to a client; a link whose reply was lost stays under `update/links/` and may be deleted by hand.
- **実行と待ち診断・対処**:
  - CLI: `evorch core restart targets` / `status` / `request [--target ID] [--yes] [--no-wait] [--interrupt-on-timeout] [--user-config DIR]` / `cancel` / `interrupt (--blocker N | --run ID) [--yes]`。
  - GUI: ⚙ →「Core」→「Restart · Stop · Update…」の「Restart」タブで登録済み target ID を選び、「Restart core…」→「Restart now」で確認する（`--interrupt-on-timeout` は GUI では有効化しない）。
  - 待ちが終わらないとき・取消時は、`RestartDiagnostic`（stage・reason・最大 16 件の blocker 一覧）と事前拒否理由（`InvocationsRunning`、`ApprovalsPending`、`ArchivedChildWithoutAuthority`、`ChildReapUnconfirmed` 等）が表示される。実行中の shell で止まっている場合は、通常の操作で対象 run の shell job を終了させてから再要求する（待機中なら完了次第そのまま進む）。`evorch core restart interrupt`（GUI「Interrupt this shell…」）で listed な shell を個別中断でき、capture 前なら `evorch core restart cancel`（GUI「Cancel restart」）で取り消せる。なお、再起動準備中（`RestartBusy`）に個別の Stop を行うと `StopUnconfirmed` となり、既に入っていた Stop は有効のまま残るため対象 run と `restart status` を確認する。
  - **`HANDOFF_FORMAT_VERSION`、`RESTART_FORMAT_VERSION`、`SNAPSHOT_FORMAT_VERSION`、または Workbench の `ProtocolVersion::CURRENT` を上げる PR は、PR 本文に「cold 再起動が必要（稼働中の core を clean stop し、完全終了後に対象ビルドを cold 起動する）」と明記する。**
- **`StorageDrained` で未保存の stream event を扱う方針（#1321 対応ビルド）**:
  - 非 escalation audit の event が append 時に **1 件の `EventSize` 上限を超過**、または **event の secret guard で拒否**された場合、その event は未保存のまま、他の必須処理が成功すれば planned restart を続行する。非監査の secret 拒否も許容し、clean stop と判定を統一するのは lead の明示決定（`question-8f4a37442f6dfb2391a5cb60a4481239`）による。
  - subscriber の join と writer barrier が成功した場合だけ、旧コアの `core-<pid>.log` の `evorch_core::restart_diagnostic` に未保存の件数と先頭サンプルの固定 kind/subkind を理由ごとに WARN 1 行で記録する。上限超過は実際のバイト数と上限、secret 拒否は guard の field と rule を添える。本文や run・thread・call ID は記録しない。この WARN は exec や引き継ぎの成功を意味しない。
  - escalation audit の拒否、その他の書き込み失敗、usage flush の失敗、barrier の失敗・ACK 不明、join の失敗では続行しない。復元の正本の保存と引き継ぎ前の検証は引き続き必須。通常 shutdown と cleanup が新たに開始する drain は従来の厳格な判定のまま。
- **`--interrupt-on-timeout`（planned force）の効く範囲**:
  - 既定は off（`--yes` は確認省略のみでこのフラグを有効化しない）。自然待ち期限に **+30 秒**（`ForcedSafePoints`）を追加する。
  - **未送信（not dispatched）と証明できた tool call（承認ゲート待ち等）を元の call ID で 1 回だけ中断決済するに留まり、実行中の shell / PTY / MCP / `run_js` を止めるフラグではない。**承認待ちも自然期限で取り消される。
  - +30 秒を超過した場合、**capture 前なら取り消して受付を再開（cancel/reopen）** し、**capture 後なら exec を禁止して `FailedClosed`** に遷移する（旧コアは新規受付を開き直さないためログを確認する）。
- **archive とプロセス境界**:
  - archive 中のスレッドの待機中ルートは配送を延期し（unarchive 後に現在権限を再確認して配送）、archive 済みの未完了の子がある場合は拒否する（`ArchivedChildWithoutAuthority`）。
  - CLI invocation（`evorch run`）実行中の planned restart は受付前で拒否され、CLI invocation と承認権限はプロセスをまたいで継続しない（承認は再起動後に再承認が必要）。

### 2. core stop（CLI・GUI）・`SIGTERM` / service-manager による停止

- **個別の Stop / idle exit と clean stop の違い**:
  - **個別の Stop**（`stop_chat` / `stop_run` / `evorch run` 終了）は対象 run/subtree のみを停止し、コアは稼働を続ける（Stop された run は次回起動で自動再開しない）。`stop_chat` は画面で見た root と停止範囲（root のみ / 活動中の全子孫の ID 集合）を必須で運び、コアの現状と一致しなければ何も止めず `Conflict`（`StopTargetChanged`、`AfterResync`）で拒否する（#1468）。
  - **idle exit** は接続 0 かつ作業なしが `idle_grace_secs` 継続した際の自動終了。
  - **operator による clean stop**（Linux）は `CleanStop` 所有者が新規受付を閉じ、実行中作業を安全点で捕捉・barrier・seal してコアプロセス自体を終了する（次回 cold 起動で対象 run を自動再開できる）。
- **停止操作**:
  - **CLI**: `evorch core stop [--yes] [--user-config DIR]`（connect-only。v5 未対応コアでは `SIGTERM` / `SIGINT` での手動停止を案内する）。
  - **GUI**: ⚙ →「Core」→「Restart · Stop · Update…」の「Stop」タブで「Confirm core stop」。**停止を要求した GUI（および `CoreShuttingDown` を受信した GUI）は、明示的に `Reconnect` するまで自動で接続・起動しない。**
  - **`SIGTERM` / `SIGINT`・service-manager**: 同じ `CleanStop` 経路に入る。service-manager で停止・更新する場合は自動再起動を止めてから停止し、PID の完全終了を待つ。
- **45s / 75s の内訳と早期終了**:
  - 自然待ち上限 `NATURAL_WAIT` は **45 秒**、封緘予算 `SEAL_BUDGET` は受付から通算 **75 秒**（45 秒に加算ではない）。
  - 自然待ちは、**同じ既存接続上の確認済み 2 件目の要求**（CLI 対話確認または GUI「End natural wait…」で、**別プロセスや新規接続からの要求は 2 件目に含めない**）、または **内部 stop 開始後の最初の実 `SIGTERM`/`SIGINT`**（signal 起点時は 2 回目の実 signal）で早期終了する。
  - **45s / 75s は退出の SLA ではない**（子プロセス回収や未完了 I/O による OS プロセス退出時刻を保証しない）。
- **次回起動と DB / WAL**:
  - clean stop はコアプロセスを完全に終了するため、**次回はコアの起動が必要**になる。
  - `#1174` 以降の clean stop は writer 終了時に `PRAGMA wal_checkpoint(TRUNCATE)` を試行して WAL を空にするが、**空になることは保証しない**（外部 reader 残存時や異常終了時は WAL が残り、checkpoint の busy は警告だけで、CLI の `Seal confirmed` も PID の退出を保証しない）。バックアップを含め、DB（`evorch-events.db`）と `-wal` / `-shm` は常に一組で扱う（[storage-maintenance.md](../storage-maintenance.md#committing-resume-intents-and-wal-recovery)）。
- **停止中の保守（restart・stop とは別の操作）**: PID の退出と、WAL が空または存在しないことを確認してから進む。stop も planned restart も保守を自動では行わない。(1) `auto_vacuum` の切替、(2) 空きページを返す `PRAGMA incremental_vacuum`、(3) INCREMENTAL の DB への手動 full VACUUM は別の操作で、対象の DB と手順は [storage-maintenance.md](../storage-maintenance.md#returning-only-free-pages-while-stopped-pragma-incremental_vacuum) の表を正本とする（`evorch maintenance vacuum` は INCREMENTAL の DB では「nothing to do」で終わり、バックアップも VACUUM も行わない）。

### 3. cold 起動時の自動再開と「要確認」

- **自動再開の条件**: cold 起動時は、**一意で検証済みの完全な clean seal と現在の権限（thread・project・binding・catalog/tool 整合）が揃っているときだけ**自動で再開する（`resume_intent` 単独では再開しない）。
- **保存形式の更新**: seal の `storage_version` は起動する core の最大対応 schema version と完全に一致する必要がある。DB 自体を新しい schema に更新して起動できても、旧 version の seal は採用しない。#1312 対応ビルドでは、候補外の seal で確認できた不一致を `restart_transactions.failure_reason` と `core-<pid>.log` の `evorch_core::restart_diagnostic` に記録する。たとえば `storage_version mismatch` の `sealed` は保存時、`current` は起動時の version を表す。
- **復元時に旧形式への読み替えはしない**: 保存済み descriptor が現行形式の必須項目を満たさない場合、復元を拒否する。「保存形式の不一致」は現行型で読み取れないことを示す。データの破損やビルド更新が原因だと断定する表示ではない。
- **「要確認」は 2 種類ある（処分の手段が違う）**:
  1. **処分できる graph**: quarantine された graph / component。`evorch core quarantine list` や `evorch core graphs list` に **ID が出る**。この ID だけが管理 CLI の処分対象になる。
  2. **ID のない run（`NoCommittedManifest`）**: 復旧記録（recovery manifest）がなく、再開意図だけが残った run。**graph ID がなく、管理 CLI の一覧にも出ない**ため、`quarantine` / `graphs` では処分できない。たとえば停止時に shell が実行中だったため seal から除外された component（「shell active at end of natural wait」）は復旧 manifest を作らないので、これに当たりうる。診断（`core-<pid>.log` と通知の「N run(s) without committed capture evidence」）と該当する会話の状態を確認し、必要なら会話から作業を指示し直す。
- **「要確認」になる条件**: unsealed 終了、重複または破損した seal、seal 後の永続状態変化（全体が要確認）、現在の権限・設定・tool カタログ不一致（該当 component のみ要確認）、および CLI invocation は自動再開せず quarantine / `NeedsAttention` となる（承認権限も引き継がれず再承認が必要）。
- **要確認になったときの明示操作**: `core-<pid>.log`（`evorch_core::restart_diagnostic`）を確認する。**一覧に ID が出たものだけ**、`evorch core quarantine list|show|discard ID [--yes]` または `evorch core graphs list|show|release|resume ID [--yes]` で明示的に処分する（未処分 graph が残る間は次の `restart request` が `Conflict` で拒否される）。ID のない run は、上の 2. のとおり診断と会話で確認する。

### 4. protocol v3/v4 から v5 への初回切り替え手順

v3/v4 の旧 core は `evorch core stop`（protocol v5）を持たないため、初回は手動停止と cold 起動で切り替える。v5 の CLI で v3/v4 のコアに `core stop` を実行しても、接続の handshake で拒否される（SIGTERM の案内が出るのは、接続が成立した後で clean-stop の capability がないコアだけ）。v3/v4 には次の手順を使う。

**切り替え前の注意**:
- **v3 は SIGTERM を受けても clean seal を作らない**（#1163 より前の build）。旧 core を止めても、実行中の作業は新 core に自動では引き継がれない。
- 旧クライアント（`evorch run` など CLI invocation）を閉じると、その invocation が所有する run と subtree は**停止する**（終了時、または最後の接続が切れたとき。新 core には引き継がれない）。そのため手順 1 で旧クライアントを閉じる**前に**、続ける必要がある作業を完了させるか、結果や状況（メモ・成果物・commit など）を保存しておく。

1. **旧 core の自動再起動を止める**: 作業の完了・保存の後、旧 GUI・クライアントを閉じ、systemd 等の service-manager による自動再起動を無効化・停止する。
2. **`kill -TERM <PID>` を送る**: `pgrep -af evorch-core` で PID を確認し、`kill -TERM <PID>` を送る（`SIGKILL` は使わない）。
3. **`tail --pid` で退出を待つ**: `tail --pid=<PID> -f /dev/null` 等で旧 PID の退出を待つ。**旧 PID が退出しても seal 成功の証明にはならない**（旧版や unsealed 終了でも同じように退出する）。
4. **新しい build を明示的に起動する**: v5 の `evorch-core --config-dir <dir> [--web] --foreground`（または更新後の service-manager）を明示的に起動する。
5. **`status=ready` を確認する**: `evorch-core` の stdout（JSON 一行）に `"status":"ready"` が出力されたことを確認する。
6. **v5 の CLI / GUI で接続する**: 手順 4 で起動したコアと同じ設定ディレクトリを、管理 CLI の `--user-config <dir>` に必ず指定する（省略すると既定の設定ディレクトリのコアに接続し、別のコアの結果を見てしまう）。`evorch core restart status --user-config <dir>` / `evorch core quarantine list --user-config <dir>` / `evorch core graphs list --user-config <dir>` や v5 GUI で接続し、要確認 graph（一覧に出る ID）の有無を確認する。ID のない run は、上記「要確認は 2 種類ある」のとおり診断と会話で確認する。

> **PR 20 以前（`owners.db` 等を含む旧 core）からの切り替え補足**: 設定ファイルに `[ownership]` 節が残っていると新 binary は `InvalidField` で起動を拒否するため、切り替え前に節ごと削除する。初回起動で storage migration v81 が適用され downgrade 不可のため、戻す可能性がある場合は事前に `evorch-events.db*`（`-wal` / `-shm` 含む）を退避する。`owners.db` は新コアが触らないため残っていても害はなく、`.ownership-lock` と `.ownership-writer-lock` は新コアも使い続けるため削除しない。

### Team 廃止を含む build への更新（PR #1346）

1. 旧 build で Team 作業を終え、必要な board の情報を別途保存する。初回起動時の storage migration v97 で `team_ledger` が削除され、旧 Team run は再開できない。
2. 設定から `[team]` を削除する。残っていても通常のロードでは未知キーとして警告され、無視される。
3. 旧 core を停止し、完全終了を待ってから core とクライアント（GUI / CLI）を揃えて更新し、cold 起動する。Workbench protocol は v17 になり、旧クライアントは混在できない。
4. 通常の run は旧 clean-stop seal による自動再開ではなく、保存済み snapshot から通常の再開操作（non-handoff）で継続する。

### Restoring a core database from a backup (federation)

A core restored from a backup must run `evorch-core federation rotate-instance` (with the same `--config-dir`, while no core is running) to give federation a new instance ID before it accepts any request (ADR 0050 §5).

## Review and acceptance policy for this migration

- A must finding is limited to product malfunction, data corruption, security,
  hang/flaky behavior, or a factually incorrect statement.
- Review is limited to two exchanges; after that the parent adjudicates.
- Mutation is optional and limited to effective representative cases. It is
  not a required acceptance condition.
- One PR per theme; there is no file-count cap. Do not create placeholder-only
  registration PRs.

## Stage 17 (PR B): `evorch run` is a client of the core

`evorch run` neither opens the configuration database nor builds a runtime. It
meets the core of its configuration (`connect_core`, which starts one when none
runs), asks it to start an *invocation* and follows that invocation. A core that
cannot be reached is the command's failure (exit 1): there is no embedded
fallback. `--db`, `--web-tools-enabled` and `--run-js-enabled` are refused with
the reason: the database and the settings belong to the core every client shares.
`--thread <id>` and `--no-wait` are new. The command declares itself
`LocalSurface::Cli`, so the core records what it starts as `Surface::Cli`
(`eval` and the maintenance commands still connect as before).

What an invocation owns is **its own run and that run's subtree**, nothing else.
Ctrl-C, a lost connection and the end of the process stop that and nothing more;
input the invocation sent to a run it does not own is withdrawn while it is
queued and detached once it was taken (the run is left alone). A request whose
outcome is unknown is never sent again.

| Contract | Where it is held | Where it is tested |
|---|---|---|
| `StartInvocation` / `EndInvocation` / `GetInvocation`: only a human on `Surface::Cli` with a client id may start; the same id with the same request answers `already_started`, another request under the id is `Conflict`; only the starting client may read or end it; the run is a one-shot run on a thread bound like a chat, so its questions and approvals reach every client | `workbench_host::ingress::namespaces::execution`, `workbench_host::invocations`, `commands::invocation` | `crates/workbench-host/tests/conversation_suite/invocation.rs` |
| Ending (Ctrl-C, `EndInvocation`, the client's last connection closing, a stopped client) stops the owned run with `StopScope::Subtree` and nothing else, and only while the run is still the execution the invocation started (the incarnation it saw at the start): the check and the stop are one step under the run's restore gate, which a resume also takes, so a run a screen resumed since, and its children, are left alone; a repeat is not an error; the stop of a lost connection is retried, not a command sent again | `invocations::InvocationRegistry::end` / `client_left`, `AgentRuntime::stop_incarnation` | `invocation.rs`; `crates/core-client-e2e/tests/chat_suite/run_cli.rs` (`ctrl_c_…`, `a_lost_connection_…`: a run started by another client keeps running; `an_invocation_that_ended_does_not_stop_the_run_a_screen_resumed`: natural end, resume by a screen, then the old invocation ends: nothing is stopped) |
| Input to a run the invocation does not own: queued → withdrawn, taken → detached, the run is not stopped | `invocations::InvocationRegistry::end_record` | `invocation.rs::input_to_a_run_the_invocation_does_not_own_…` (host level only, see the limits) |
| The terminal asks the questions and approvals of the invocation's thread (blocking questions of the owned run's subtree, approvals pending on the thread), once per id and revision; an approval is denied when no answer can be read. The terminal and the invocation are followed at the same time: a question or approval that is no longer pending (answered or decided on a screen), the end of the run or a lost connection ends the wait for the terminal, and the stdin reader thread does not keep the process from ending. An approval whose summary was cut short (`summary_truncated`) is approved from the terminal only after its complete input (at most 256 KiB, read with `GetApprovalInput` and checked to be whole) was shown; otherwise the terminal says why, can only deny it or leave it pending for a screen, and `Asking` refuses an approval from any prompter | `cli::run::Asking`, `Terminal` | `run_cli.rs::a_question_is_asked_on_the_terminal_…`, `a_question_answered_on_a_screen_ends_the_wait_for_the_terminal` (the terminal never answers; success is the command's end), `an_approval_cut_short_is_approved_only_after_…`, `an_approval_whose_complete_input_cannot_be_shown_…` (a `y` does not approve); `cli::run` unit test `y_approves_only_what_was_shown_whole` |
| `--no-wait`: no prompt; a run that needs an answer ends the command with exit 3 and the owned run is stopped | `cli::run::execute` | `run_cli.rs::without_waiting_a_question_…` |
| Exit codes: 0 succeeded (or the input reached its run), 1 failed, refused, unreachable or outcome unknown, 3 needs input with `--no-wait` (or no answer could be read), 130 interrupted | `cli::run::Outcome::render` | `cli::run` unit tests, `run_cli.rs` |
| **Provisional restart refusal (until 5b-R).** While a CLI invocation runs, a planned restart is refused before the gate is taken and before anything is captured, with a reason the user sees (`Busy`, `UserActionRequired`: "N CLI invocation(s) are running …"). The decision and the admission of a new invocation take the same lock (`HostRestartGate`), so no invocation starts between the check and the claim; a restart that claimed admission refuses new invocations (`Busy`) until the host reopens or the claim is released. A connection alone (a screen, the management CLI) is not counted | `runtime::quiesce::host_restart` (`enter_invocation`, `claim_restart_admission`), `RestartCoordinator::request_with_source`, `public::implementation::inspect_request` / `commit_request` | `host_restart` and `restart/tests.rs` unit tests; `public_restart_coordinator/invocation.rs` (the public facade); `run_cli.rs::a_restart_is_refused_while_a_cli_invocation_runs_…` |
| A crash does not bring a CLI run back: the invocation record lives in memory only; the command never sends `StartInvocation` again after a lost connection (the outcome is unknown, exit 1); recovery restores only what a *planned* restart captured, a planned restart is refused while an invocation runs, and an unplanned crash captures nothing | `InvocationRegistry` (no persistence), `run::execute` (one send), the restart refusal above | By construction. An integration test that crashes a core while a CLI run is active and checks that the run is not revived remains follow-up work |
| **Cache contract.** A CLI invocation is the core's run: its second request extends the first (model, cache key, tool schema, prefix) across a blocking question and its answer; starting, following and answering add nothing to what the model is sent | the runtime, unchanged | `crates/evorch-core/tests/core_cli_run_cache.rs` (input-derived mock cache, `assert_append_only`; registered in `scripts/contract-test-filters.sh`) |
| The command line (`--db` and the settings overrides refused before a core is looked for, usage) | `cli::run::parse_args` | its unit tests, `crates/evorch/tests/run_e2e.rs` |

`evorch run` reads the invocation when an event arrives and also once a second
without one: the event stream is a wake-up, not the only way the command learns
the outcome.

Known limits, left for later stages:

- 5b-R (a CLI that survives a planned restart) is not done: until then the
  restart is refused while an invocation runs. The refusal is the user's only
  signal; the CLI does not wait for the restart to be possible.
- Input withdraw/detach is only partly tested. The host test
  (`invocation.rs::input_to_a_run_the_invocation_does_not_own_…`) covers
  queued → withdrawn and asserts `detached_inputs` is 0; the *detached* case
  (input the run already took) is not tested anywhere, at the host or through the
  command line, and neither is the end of such an invocation by Ctrl-C or a lost
  connection. `--thread` on a thread
  with a live run sends the prompt as input to that run (`InputOnly`); on a
  thread without one it starts a new run on that thread. Whether that new run
  sees the thread's earlier turns is not tested here.
- The run is a one-shot, non-interactive run of the chosen role, like the old
  headless run: it ends after its turn. A run that needs an answer waits for it
  (or ends with exit 3 with `--no-wait`). The project root is used as given; a
  root that is no registered project gives a thread without a sidebar entry.
- The embedded run was removed with `headless::run_headless`; the scenarios of
  `headless_e2e` (user agents from a configuration directory, web tools and
  `run_js` switches, persistence to a `--db`) are properties of the core's
  composition now and are not exercised through `evorch run`. `recorder` is no
  longer a dependency of `evorch`.
- `crates/evorch/tests/run_e2e.rs` starts the `evorch` binary, which refuses to
  run without the process guard bundle that `scripts/guard-cargo.sh` sets up;
  like `evaluation_e2e.rs` it only runs under that script.

## Reserved migration numbers

Storage migrations are numbered from one shared ledger kept by the
Orchestrator, but the ledger below is old: the number to use is the highest one
in `crates/storage/src/migrations` plus one (v65 is used by #623; the next free
number at I-14 is v66). v62 (07b-1, #602) and v63 (07b-2, #603) are merged; v64
was taken by 07b-2b (learning attempts). S0 and I-14 add none. A PR that needs a
migration takes the next free number from the implementation, and at most one
numbered migration PR waits to merge at a time.

## Stage 19b-C D2: the local tools and the JS worker leave the CLI

ADR 0045 §20 (19b-C, second half). The `evorch` CLI is a thin client of the core: its only workspace
dependencies are `workbench-client`, `workbench-protocol`, `core-instance`, `core-launcher` and, for dev,
`test-socket-dir`. `scripts/workbench-boundary-allowlist.txt` has **no entry** and the check fails if one comes back, together
with its dependency or alone. A run of the repository (no metadata argument) reads only that file, found from
the script's own root whatever the working directory, locked at zero; it does not accept
`WORKBENCH_BOUNDARY_ALLOWLIST` or `WORKBENCH_BOUNDARY_ALLOWLIST_LOCK` (set, even empty, is an error with exit
status 2). Only the fixture tests, which pass a metadata file, choose their own allowlist and `ratchet`. The
GUI has none either.

| Part | Where it runs now |
|---|---|
| `evorch run`, `eval run`/`eval report`, `reindex-threads`, `maintenance backfill-events`, `core ...` | the `evorch` CLI, a client of the core. `backfill-events` and `eval clean` are told apart in `cli::route` before the rest of `maintenance` and `eval`: `backfill-events` never falls back to the offline tool |
| `maintenance` (all other commands), `inspect`, `eval clean`, `benchmark` | package `evorch-offline` (bin `evorch-offline`, lib `evorch_offline` for its integration tests). The CLI *replaces itself* with the `evorch-offline` beside it (`exec`), so arguments, standard streams, signals and the exit status are the original invocation's, and a lock the tool holds is the lock of the process the caller started: killing it releases the lock. The helper is found only beside the running executable: no `PATH` search, no shell, no embedded copy. A missing or unrunnable helper is a message on stderr and exit status 1; no core is started |
| the `run_js` worker | package `evorch-js-worker` (bin only). No guard, no logging, no panic capture, no child process; stdin/stdout are JSON Lines only. The core and `evorch-offline` find it beside their own executable (`EVORCH_JS_WORKER` names the worker executable itself) |

Process guard: the callers named by a distribution bundle are exactly the real core ELF (role `core`) and
`evorch-offline` (role `offline`). The CLI binds nothing (it has no guarded child; the core it may start binds
itself, and `evorch eval` run by the Evaluator is a child of the core's guard); the worker is a target.
`valid_recipe` accepts the core-only sealed product and this product, nothing else
(`process-guard/tests/delivery.rs`). A development build binds with `scripts/guard-artifact.sh bind-callers`
(`scripts/guard-cargo.sh` does it for tests); a plain `cargo build -p evorch` no longer produces a working
installation, because the helpers are other packages (see "Compatibility notes" (d)).

### Compatibility notes

Command names, arguments, output and exit statuses are unchanged (help 1, success 0, failure 1,
`run --no-wait` waiting for input 3, Ctrl-C 130). What is different:

- **(a) A broken guard bundle and an online command.** The CLI used to bind itself first and stopped with
  `evorch: process guard bundle validation failed` (exit 1) before it read its command line. It binds nothing now:
  it parses the command line, goes looking for a core, and the core (which binds itself) refuses to start under that
  bundle. Fixed by `evorch-offline/tests/entrance_e2e.rs`: the real core under a bundle that does not match it
  exits with `process guard bundle validation failed`, and `evorch run ...` under it prints
  `cannot reach the evorch core (No such file or directory (os error 2)); evorch never works without it` on stderr,
  nothing on stdout, exit status 1. A line the CLI refuses (`run --db x`) is refused with its usual message whatever the
  bundle. The tools keep the old behaviour: `evorch-offline` with a missing or mismatching bundle prints
  `evorch: process guard bundle validation failed` and exits 1 before it opens anything.
- **(b) Panic capture.** The CLI no longer installs `runtime::panic_capture`; `evorch-offline` (which runs agents for
  `benchmark`) does.
- **(c) `EVORCH_JS_WORKER` and `evorch js-worker`.** The variable names the worker executable
  (`evorch-js-worker`), run with no arguments; a CLI is not accepted in its place. The `evorch js-worker`
  subcommand is gone.
- **(d) Development builds.** `cargo run -p evorch -- benchmark ...` and every other local tool need the sibling
  built and placed: `cargo build -p evorch -p evorch-offline -p evorch-js-worker` (and `-p evorch-core` for the
  core), then `bind-callers` on Linux; run `target/debug/evorch`. `docs/dev/benchmark.md` has the commands.
- **(e) Messages.** Where no JS worker can be found the error no longer tells the user to put the evorch CLI there: it
  names `evorch-js-worker`, the place it was looked for and `EVORCH_JS_WORKER`. Tool descriptions, schemas and
  results of `run_js` do not name the worker; this note is about the diagnostic only.

Prompt cache: nothing sent to a provider changes (history, tool names, descriptions, schemas and their order,
settings, affinity key). The worker's location appears in no request. No new cache boundary.

### Tests

The tests moved with the code. `crates/evorch-offline/tests/{maintenance,inspect,lane_inspect,benchmark}_e2e.rs` are
the former `evorch` tests of those names (the online `backfill-events` parser test stayed in
`crates/evorch/tests/backfill_e2e.rs`); `crates/evorch-js-worker/tests/run_js_e2e.rs` is the former
`run_js_e2e` (its test about the CLI under a bundle became the entrance tests). The entrance tests,
`crates/evorch-offline/tests/entrance_e2e.rs`, lay out an installation (the real `evorch`, `evorch-offline` and the
guard bundle) and show what only the entrance can: the helper is found beside the CLI and not through `PATH`, a
missing or unrunnable helper fails, output and exit status are the helper's, the CLI replaces itself (the process the
caller kills is `evorch-offline`, and its lease is released), the usage of `eval clean` equals the CLI's, and the
helper refuses a missing or mismatching bundle before it does anything. They need two executables of another
package: `EVORCH_ENTRANCE_CLI_EXE` and `EVORCH_ENTRANCE_CORE_EXE`, which `scripts/guard-cargo.sh` exports from the
build metadata of the run; **an unset variable fails the tests, it never skips them.** The B3 matrix
(`core_sigkill`) uses `EVORCH_B3_CLI_EXE` (the real `evorch eval run`, a child of the core's guard, no bundle) and
`EVORCH_B3_JS_WORKER_EXE` (the worker, a single process with no child).
