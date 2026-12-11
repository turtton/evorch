# evorch-core (ADR 0045 P7a)

```sh
evorch-core --config-dir ~/.config/evorch --web --foreground
curl http://127.0.0.1:7878/api/v1/health
```

`--config-dir` is the directory for settings, credentials, `evorch-events.db`, and artifacts.
When omitted, the existing user config directory is used. P7a always runs in the foreground;
it does not daemonize and is not started automatically by the GUI. Readiness is announced
after the Unix and Web listeners have bound, as a single JSON line on stdout
(`status=ready`, `socket`, `core`, `web`). If a process is already starting or running for
the same canonical config directory, the exit code is 2; any other startup error exits with 1.
The existence of a PID file or socket is never used to decide whether a process is alive.

User-layer `config.toml`:

```toml
[core]
idle_grace_secs = 60

[web]
enabled = false
port = 7878
allowed_hosts = ["my-host.my-tailnet.ts.net"]
allowed_origins = []
```

Web binds to `127.0.0.1` only when explicitly enabled. `--web` sets `enabled=true` for
this launch only. The project layer cannot enable Web. The local loopback Host and the
same Origin are allowed by default.

### Changing Web access while the core runs

Saving **Features → Web access** applies at once, without a restart: turning it off closes the
listener before the save returns (requests already accepted are not interrupted); turning it on,
or changing `port` or `allowed_hosts`, starts the new listener. A new port is bound before the old
listener is released, so if it cannot be bound (for example it is in use) the core keeps serving
on the old port and the card shows the reason with a Retry button. Saving the port the core
already listens on (for example the actual port after `port = 0`) does not rebind. Only the keys
the card changes are written; `allowed_origins` is edited in the Config file only.

Only a save from Features applies live. Saving the Config file or editing it by hand still waits for a
restart, and the Features restart band names Web access while the file and the running core differ.

Startup failures: if `[web] enabled = true` comes from the settings only and the port cannot be
bound, the core still starts (Unix socket only; `web` in the ready line is `null`) and Features
shows the failure with Retry. With `--web` the same failure exits with 1.

`--web` always wins over the settings, also while running: a core started with `--web` keeps
serving when `enabled = false` is saved (the file is written; Features shows "Forced on by
--web."), and a planned restart passes `--web` on to its successor. Only an explicit Retry applies
the saved values to a `--web` core.

Example for connecting from a smartphone:

```sh
tailscale serve --bg http://127.0.0.1:7878
```

Register the actual host name that Serve prints (without scheme or port) in `allowed_hosts`.
A same-origin Serve needs no addition to `allowed_origins`. Add a full Origin such as
`https://frontend.example` only when you place a separate frontend in front. There is no
authentication of its own, so treat Tailscale authentication and ACLs as the trust boundary,
and do not expose the core through a public reverse proxy.
The UI in this PR uses the assets of the existing adapter. The smartphone UI (P6) is a separate PR.

`core.restart.targets` (the executables a planned restart may launch) cannot be changed by
saving settings from Web. This holds for loopback and Tailscale Serve access even from a browser
on the same machine, and the Host, Origin, and session are not used for that decision. The only
way to change it is to save the entire settings file from a local GUI whose Unix socket peer user
the core has verified to be the same OS user as the core; you may also edit the settings file
directly. When the file cannot be read as the current settings, it can likewise be saved only
over the same verified local connection. Saving neither executes nor approves a restart, and
the target list is re-read when a restart is prepared.

## Memory (glibc arena limit)

On Linux/glibc, `evorch-core` calls `mallopt(M_ARENA_MAX, 1)` immediately after startup
(right after `at_entry()`; the same entry point is used after the exec of a planned restart)
to limit malloc arenas to the single main arena. This makes it easier to reuse freed pages after
allocations made on multiple threads, such as when reading history, and keeps resident memory down.
When `MALLOC_ARENA_MAX` or `glibc.malloc.arena_max` in `GLIBC_TUNABLES` is specified
(including empty or invalid values), nothing is called, the decision is left to glibc, and the
environment variables are not rewritten. If the call fails, a fixed-text warning is written to
stderr and startup continues. Nothing is done in the GUI, the CLI, or on non-glibc systems.

## CPU limit for the sandbox shell

When Linux cgroup v2 and the systemd user manager are available, a single CPU-time budget is
applied to the `isolated` and approved `network` shells of the same core, and to their descendants.
This includes pipes, PTYs, background processes, execution through `run_js`, and eval replay
within the same core.
The project slot of a replay is shared with the project it was recorded from, not with the working clone.
It does not apply to the core itself, to `unsandboxed`
(including yolo approval), the GUI terminal, MCP, LSP, git, or the browser.
This is neither a fixed allocation nor a reservation of CPU; even when several shells run at the
same time, the limit applies to their **total**.

```toml
[sandbox]
cpu_limit = 6
```

When omitted in the user settings, `max(1, N − 1)` is used, where `N` is the number of logical
CPUs the core recognizes as available. An explicit value is a positive 32-bit integer and is not
rounded down to `N`.
Writing the same key in the project's `.agents/evorch/config.toml` lets you narrow the limit further
within that project. The effective value is `min(project, global)`. For example, with a global
value of 6, 2 for A, and 8 for B, the total of A's shells is 2, and the total of all shells of A, B, and others is 6.
The user layer reads, after `config.toml`, the files that the root `include` array names explicitly,
in array order (globs in lexicographic order), and later entries win. `config.d/` is not read unless
it is listed in `include`, and the project layer reads only `.agents/evorch/config.toml`
(neither `config.d/` nor `include`). An invalid global value is a configuration error;
if the project's final setting is invalid, a warning is logged and the global value is used.
No other `[sandbox]` setting can be changed from the project.
It cannot be overridden by environment variables or the CLI.

Restart the core to apply a change. When the OS is unsupported, the user manager is absent, or
placement would drop an existing CPU or memory limit, the reason is recorded in the core log and
the shell runs under the conventional sandbox. When placement cannot be confirmed, the command is
likewise not re-executed and the launch continues. However, if the reaping of the management
command cannot be confirmed either, that shell is not started, and the core treats shutdown
as having unconfirmed reaping.

Placement is done only when the core and the user manager are confirmed to be in the same PID
namespace. Registration is addressed to the D-Bus unique name of the verified manager. If the
connection target becomes stale, it is verified again at the next preparation. This verification
cannot rule out a same-user case in which a PID number and a `/proc` path happen to match in a
different PID namespace. This residual risk is accepted as a premise of the current design.

In the future, `PIDFDs` can let the kernel guarantee the identity of the target process.
In an unloaded probe, passing socket activation fd 3 to `busctl` v262 through
`LISTEN_PID` / `LISTEN_FDS` yielded `PIDFDs ah 1 3`.
The current guard does not provide this fd handoff, so the product does not use it.

## Lifecycle and ownership

The Unix socket prefers the verified `$XDG_RUNTIME_DIR/evorch-core-<uid>/<config-identity-hash>.sock`.
Only when `XDG_RUNTIME_DIR` is unset is `/tmp/evorch-core-<uid>/` used.
When it is set, it must be an absolute path, a real directory, owned by that UID, mode 0700, and not a
symlink; an invalid, nonexistent, or too-long path makes startup fail (there is no silent fallback).
The directory (0700), the socket and lock (0600), the owner, and symlinks are checked.
The startup lock and the flock held until the process exits are placed in
`.evorch-core.start` / `.evorch-core.lock` inside the canonical config directory. Launches with
different runtime-directory settings still share the lifetime lock of the same DB.
A stale socket is reclaimed only after the lifetime lock has been acquired. The lock file is never unlinked.

The core exits automatically only when there are zero real connections from the GUI, the CLI
(Unix socket), and Web, there is no running work, and this state has lasted `idle_grace_secs`
(stage 18a). Merely having Web serving enabled does not keep it alive. HTTP keep-alive and SSE
also keep it alive for as long as the connection lasts. Observing a connection or disconnection
resets the grace period, and the full grace period starts over from the last disconnection.
0 seconds means immediate idle exit. A grace period too large to be represented by the platform
clock is treated as having no deadline and never overflows.

A completed interactive turn that is simply waiting for the next ordinary chat input counts as
"no work". A phase of `Waiting` alone is not idle; the turn completion record and the presence of
unprocessed input, interrupt messages, and compaction are checked. Active turns, active waits
(tools, child runs, lanes, escalations, and so on), shell jobs, background/area work, evaluations,
recovery retries, persistence of lane admission/stop, and restart/drain continue to keep the core alive.
Until the recovery of P9 (stage 06) is complete, unanswered questions (including non-blocking ones
and questions from stopped requesters) and approval authority are also retention reasons, and the
core does not exit if reading the saved questions fails. 18a does not add recovery or automatic
answering for these.
SIGTERM/SIGINT use the same shutdown path (stop accepting, close connections/SSE, drain runs/checkpoints
and shells, flush persistence, release leases and locks).
(The owner quiesce in the earlier shutdown path was removed in PR 20 (#866) together with the owner
mechanism of ADR 0024.)

> **Historical note (removed in PR 20 / #866).** The ADR 0024 owner registry (`owners.db`) described
> in the next paragraph has been removed; the core neither creates, reads, nor writes `owners.db`.
> There is no reservation of owner rows for new chat threads, and no `PermissionDenied` caused by
> ownership by another GUI.
> For the switchover procedure, see
> "[Update, stop, and switchover procedures (restart / clean stop / protocol v5)](../dev/single-core-integration.md#更新停止切り替え手順restart--clean-stop--protocol-v5)"
> in [single-core-integration.md](../dev/single-core-integration.md).

P7a is the additional owner of ADR 0024. The registry uses the same
`${XDG_STATE_HOME:-~/.local/state}/evorch/threads/owners.db` as the GUI.
It reserves only unregistered owner rows of new chat threads, and does not claim or hand off
existing rows. Writes to threads owned by another GUI get `PermissionDenied`. Released rows are
not acquired automatically either, so editing existing conversations and transferring ownership
after a restart are follow-up work.

At startup it reads the project id/root from `sidebar.json` and also publishes the current directory
under a stable project id. Projects can be fetched with `ListProjects`.
The draft and archive state of the sidebar is not rewritten. With a configuration that has no model,
no tools are registered at all; history and health can be viewed, but model execution fails.

## Durable queue for learning

Learning jobs are queued in a durable queue (`learning_jobs`). At admission, the dedup claim,
the Pending job, and the immutable evidence are created in a single transaction. The state
advances Pending → Started (CAS) → Finished / Failed / Abandoned and never goes back.
When the core restarts, it takes over only the Pending jobs left behind by a dead core of the same config.
It does not take jobs of the GUI, jobs of another live process, or jobs whose origin cannot be
determined to be alive or dead. Jobs left in Started are not re-run; they are made terminal and
their evidence is deleted. The shared janitor cleans up jobs of dead origins.

## Output and follow-up work

Unix/Web use the same CommandHost and Projection. Both are clients used only by the owner of
the environment, so `HostBackend` sends replies, subscription snapshots, and events exactly as
the host produced them, without masking them for display. Masking is the responsibility only of
adapters seen by third parties.
The `protect_output` of WorkbenchBackend is an exit hook called at the final layer of JSON responses
and when SSE data is serialized, and by default it returns the value unchanged.
Decode errors that do not pass through the backend also do not reflect input values. Unknown types,
unknown field names, and invalid values are not included in the error message, and JSON syntax
errors return only fixed text and the line and column.
The transport does not rewrite the runtime's input or already-sent prompts.
The SafeRestart capability is not provided yet.

> **Later update (#781 / #1184 / #1194)**: `safe_restart.v1` (planned restart, clean stop, and `--interrupt-on-timeout`) was implemented and enabled in later PRs. For the current operating procedure, see [single-core-integration.md](../dev/single-core-integration.md#更新停止切り替え手順restart--clean-stop--protocol-v5).

`CoreStatus` aggregates the number of real Unix and Web connections into `running.clients`, and
publishes the connected `connected_clients` and the Running turn's `active_turn` in
`retention_reasons`. hello, health, and GetCoreStatus use the same aggregation. HTTP keep-alive
and SSE are counted per TCP connection, without deduplicating tabs or session IDs. Only the legacy
embedding API that does not hand over a real Web owner continues to apply the conservative
`web_serving` retention.
`renderer_reconnect_grace` is a wire retention reason that represents only the finite reconnection
grace period (30 seconds) after the control connection of a CLIENT preview drops. It is not a live
client, a helper's watcher, or a running tool, so it is not counted in `running`. Nobody emits it yet in this change.
The public counters `tool_calls` / `waiting_lanes` / `shell_jobs` and their retention reasons are
not aggregated yet (0 / not listed). The actual idle decision is made not from the public status but
from the work state of the runtime, shells, and compaction, the connection census, and the activity
of accepted Web commands / SSE deliveries that remain after a disconnection. Completion notifications
of these also reset the grace period. When the normal completion of detached work cannot be confirmed
because of a panic / abort, automatic exit is conservatively suppressed.

TODO(P10/P11): The GUI and headless compositions are not changed this time, and they duplicate the
bootstrap. Having both use the bootstrap, automatic GUI/CLI connection and launch, removal of the
old ownership, live reload of settings/sidebar, and integration of the GUI trust/allowed-directory
settings are follow-up work.
P7a assembles the shared maintenance leases, the tombstone fence, and the reclaim of confirmed deletions,
but does not do the GUI sidebar archive decision or migration, or the confirmation of new retention deletions.
Automatic recovery of durable lanes and safe-point restart with automatic resume are also follow-up work, and do not replace the GUI.

## Thread maintenance and idle

~~~toml
[storage.thread_retention]
tool_body_delete_after_days = 7 # 0 disables only the removal of Tool bodies
~~~

The long display bodies of Tools are replaced with [removed by retention] when the canonical thread
(the root and all child runs) has not been updated for 7 days or more since its last activity.
This applies regardless of whether it is archived, and the overview such as the tool name, call ID,
and success or failure remains. The default of 7 days matches the existing auto-archive.
Bodies not updated for a week or more are rarely referenced, and threads that are needed can be
protected with a pin or an eval sample.
Running threads, threads waiting for input, unconfirmed admissions, unanswered questions, attached/summary
open lanes, pins, and eval samples are protected (detached lanes and incomplete goals alone do not protect).
An archived thread that satisfies the protection conditions above does not wait for 7 days, and
short inline bodies of 256 bytes or more are replaced together (this replacement is also disabled with `0`).
The provider's run_messages, run_contexts, and checkpoints are not changed, and shared blobs remain,
so this is not a complete erasure of information. GC after the references are dropped and online
incremental vacuum proceed independently. See
[Budget, duration, and maintenance while stopped](../storage-maintenance.md#tool-body-retention-period-and-online-reclamation).
Maintenance while stopped has three kinds, which are treated as separate operations: switching `auto_vacuum`
(`evorch maintenance vacuum`), `PRAGMA incremental_vacuum` that returns free pages, and a manual full VACUUM.

For [storage.thread_retention], auto_archive_after_days and archived_delete_after_days each default to 7 days, and an independent 0 stops new processing. Because the default for deletion changed from 30 to 7 days, existing archives from 7 to 30 days ago may become deletion targets in the exclusive phase of the next startup. An explicit setting of 30 is kept.

~~~toml
[storage.thread_retention]
archived_temp_file_delete_after_days = 1 # 0 means no grace period (it does not disable deletion)
~~~

The scratch directory and attachments of an archived thread are deleted after
`archived_temp_file_delete_after_days` (default 1 day, in units of 24 hours) have passed since the archive.
The archive itself (manual, automatic, or the close of a lane) stays immediate, and if the thread is
restored during the grace period, the files remain.
Unlike the other keys in the same section, `0` means "no grace period": the files are deleted at the
first opportunity after archiving, as before.
The starting point is the archive time of the family; for an archive caused only by a close, it is the
current close time (ns). An old archive without a time is treated as past the grace period.
No deadline is recorded; the existing cleanup sweep and the cleanup at core startup compare each time,
so deletion after the grace period happens at the next sweep or the next startup.
Reclaim after a tombstone and explicit disposal do not wait for the grace period. For details, see the
[configuration reference](../../intents/evorch/operations/config-reference.md#storagethread_retentionthreadretentionconfig).

PR1 does not hand auto-archive authority to the normal core (even a single core), and defers automatic archiving, attachment cleanup, and scratch hints with `AuthorityUnavailable` (during this time it does not open the DB, sidebar, or attachments, and does not take the lock). It is wired in PR2. The decision keeps no derived state and reads one family per tick directly from the canonical source. For details, see [Storage maintenance](../storage-maintenance.md#thread-auto-archive-and-online-deletion-pr2apr2b).

Maintenance backlog and future deadlines are not added to busy(). Idle exit is not suppressed merely for maintenance, and there is no separate daemon while stopped. It resumes at the next run. Shutdown / planned exit stops the retention producers, and the bridge flush / storage barrier happens after the ACK of the bounded processing in progress and the worker join. No retention commit is allowed after the barrier.
