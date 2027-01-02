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

The update kind of `core.restart.targets` (`argv`, `gui_suffix`, `core_suffix`) is read by the
GUI's Update tab on Linux and on Apple Silicon Macs. On macOS the GUI offers no built-in target,
so the table is written by hand; see [Updating evorch from the GUI](../update.md#on-a-mac-with-apple-silicon).

## Memory (glibc arena limit)

On Linux/glibc, `evorch-core` calls `mallopt(M_ARENA_MAX, 1)` immediately after startup
(right after `at_entry()`; the same entry point is used after the exec of a planned restart)
to limit malloc arenas to the single main arena. This makes it easier to reuse freed pages after
allocations made on multiple threads, such as when reading history, and keeps resident memory down.
When `MALLOC_ARENA_MAX` or `glibc.malloc.arena_max` in `GLIBC_TUNABLES` is specified
(including empty or invalid values), nothing is called, the decision is left to glibc, and the
environment variables are not rewritten. If the call fails, a fixed-text warning is written to
stderr and startup continues. Nothing is done in the GUI, the CLI, or on non-glibc systems.

## Tool sandbox per platform

The shell and git commands of agent runs run inside an OS sandbox. There is no unsandboxed fallback;
only a reviewed escalation runs such a command on the host.

- **Linux** uses bubblewrap ([ADR 0021](../adr/0021-bwrap-linux-sandbox.md)). When bubblewrap is
  missing or does not work, a configured core does not run tools.
- **macOS** uses Seatbelt (`sandbox-exec`), **an explicitly weaker guarantee level than the Linux
  sandbox** ([ADR 0052](../adr/0052-macos-seatbelt-tool-sandbox.md)). When Seatbelt cannot be
  applied, a configured core does not run tools.

The core's startup log line `tool sandbox backend` names the backend: `bubblewrap` on Linux,
`seatbelt (reduced guarantees)` on macOS, `unavailable` elsewhere. The core status sent to the GUI
carries it too (`tool_sandbox`), and on macOS the GUI's sandbox review shows "macOS sandbox
(Seatbelt), weaker than the Linux sandbox" with a link to the section below.

On both platforms a tool cache that is itself a link (say `~/.cargo/registry/index` pointing
elsewhere) is not made available: commands reach it only through the directory it points to, when
that directory is an allowed directory, with that directory's access.

### The macOS sandbox (Seatbelt)

The macOS sandbox keeps the Linux rules that matter
most: there is no fallback to running unsandboxed, the environment is an allowlist, and the
boundary (project root, scratch, allowed directories, thread read-only directories, tool caches) is
the one the file tools use. Where Seatbelt cannot be applied (for example inside another sandbox such
as Claude Code, Codex or a Nix Darwin build), tools stay disabled.

What a sandboxed command can reach besides the boundary:

- **System files**, read-only: `/usr/bin`, `/usr/lib`, `/usr/libexec`, `/usr/share`, `/bin`,
  `/sbin`, `/System/Library`, the Cryptexes, `/private/etc`, the dyld and timezone databases, the
  selected developer directory (the Command Line Tools, or an Xcode bundle's whole `Contents`),
  `/nix/store`, and the Homebrew prefix (below). `/System/Volumes/Data` and the other volume paths
  stay out.
- **The names of the top-level directories.** dyld reads `/` when a process starts, so a command can
  list the names directly under `/` (not their contents). The ancestors of every region can also be
  `stat`ed (not listed or read), so that `getcwd` and `realpath` work.
- **Homebrew** (owner decision): the prefix (`/opt/homebrew` on Apple Silicon, `/usr/local` on Intel,
  when Homebrew is installed there) is readable and executable and never writable, so tools installed
  with Homebrew work without configuration. Its `var/`, the data of Homebrew services (databases,
  logs), cannot be read. Readable as a consequence: every installed formula and cask, and `etc/`
  under the prefix, which can hold service configuration with passwords; on Intel, whatever other
  installers put in `/usr/local`. To remove the prefix:

  ```toml
  [sandbox.macos]
  homebrew = false
  ```

  The setting only narrows the boundary and is read when the core starts. Declare the parts you
  need as allowed directories instead. A directory you declare yourself (an allowed directory, or a
  project inside the prefix) keeps the access you gave it.
- **Mach services**: only user and group lookups (`com.apple.system.opendirectoryd.libinfo` and
  `com.apple.system.opendirectoryd.membership`), so `id`, `whoami` and `ls -l` show names. Through
  them a command can look up the users and groups of this Mac (and of a directory service it is bound
  to). The keychain, Launch Services, the pasteboard, Apple Events, preferences (`cfprefsd`) and
  logging are denied. The launcher clears the exception and registered ports, so a command keeps only
  the bootstrap port, and every service goes through this list.
- **Terminals**: a PTY job uses the terminal it was given; it cannot open another one.
- **The network**: none, loopback included, unless a command runs with the reviewed network
  escalation. That variant keeps the same files and adds outbound and inbound TCP and UDP (the
  host's loopback included, as on Linux), name resolution through `/private/var/run/mDNSResponder`,
  and the user's certificate trust agent (`com.apple.trustd.agent`) for TLS. Every other Unix socket
  stays closed in both, inside the project or not, so the core's control socket and the Nix daemon
  stay unreachable; so do System V shared memory and semaphores.

Gaps against the Linux sandbox:

1. **No private loopback.** The sandbox denies all loopback, so tests that start a local server need
   the network escalation. Unix sockets cannot be used either, also inside the project.
2. **No process namespace.** Host processes stay hidden and cannot be signalled, and there is no
   `/proc`, but a descendant that leaves its process group survives when the command is stopped.
   Each new owner of a scratch gets it at a new path, so such a descendant cannot follow it. `ps`
   and `top` do not run.
3. **No remapping.** `HOME` is `$TMPDIR/home` and `TMPDIR` the scratch, both real paths; a fixed
   `/tmp` path cannot be written; HOME mirrors and caches appear as links in that HOME, and layouts
   that would overlay one another are refused; tools reached only through a Nix profile link outside
   `/nix/store` are missing (as with bubblewrap). Declare a HOME directory (such as `~/.cargo`) as
   an allowed directory before a thread's first command that uses it. Once earlier commands created
   a directory at its place in the private HOME (the private `~/.cargo` with the cache links, or
   `~/a` when `~/a/b` was declared first and `~/a` later), shell commands fail with an error instead
   of running with the wrong directory, and a new thread works.
4. **Path rules, not bound directories.** A running command follows a host path that is replaced
   while it runs.
5. **Ancestor names are visible** to `stat` (not listed or read), and so are the top-level names.
6. **Mach and XPC services** are a new surface, closed by default and opened only for the list above.
7. **Hard links** between two writable regions (the project and the scratch, say) are allowed, which
   bubblewrap refuses.
8. **No nesting.** Inside another Seatbelt sandbox a configured core does not run tools.
9. **Deprecated, undocumented interface.** Each macOS release is supported only after the macOS CI
   suite passes on it.
10. **No CPU limit** (`cpu_limit` uses systemd and cgroups).
11. **Fewer features.** The Planner's own scratch and evaluation are unavailable on
    macOS. The Claude Agent SDK child runs on Apple Silicon only, with its own gaps (below).
12. **`run_js` has its own, narrower sandbox.** The JavaScript worker sees only its own file, its
    libraries and a fresh temporary directory removed when it ends; it gets no project, no network,
    no environment beyond `TMPDIR`, no Mach services and no System V IPC. Without the Linux process,
    host-name and IPC namespaces it instead cannot start child processes or other programs, can
    signal and inspect only itself, and cannot read the host name.

### The Claude subscription on macOS

A Claude subscription provider (`anthropic-subscription`) runs the pinned Claude Code through the
Claude Agent SDK in a child process ([ADR 0048](../adr/0048-claude-subscription-agent-sdk.md)). On
macOS this child runs under its own Seatbelt profile, at the same weaker guarantee level as the tool
sandbox above ([ADR 0053](../adr/0053-claude-agent-sdk-child-on-macos.md)); the provider's Account
card says so.

- **Apple Silicon and the Nix build only.** Intel Macs and builds without the bundled Claude Code
  refuse the provider before anything starts.
- **Credentials** stay in the provider's own sign-in directory below the configuration directory.
  The child never uses a keychain, and evorch never reads or writes your own Claude Code login.
- **Network**: the child reaches the Claude hosts only through the core's relay, on the one
  loopback port the core opened for it. The sign-in may also listen on loopback for the browser's
  callback.
- **Processes**: the child may start only the programs of its own bundle. When evorch waits for it
  to be gone, it waits for every process that stayed in the child's process group; a descendant that
  left the group (gap 2) is not waited for.
- **Requests**: the macOS Claude Code may ask the Claude API host for its policy limits and
  settings when it starts, which the Linux build does not.

## CPU limit for the sandbox shell

When Linux cgroup v2 and the systemd user manager are available, a single CPU-time budget is
applied to the `isolated` and approved `network` shells of the same core, and to their descendants.
This includes pipes, PTYs, background processes, execution through `run_js`, and eval replay
within the same core.
The project slot of a replay is shared with the project it was recorded from, not with the working clone.
It does not apply to the core itself, to `unsandboxed`
calls, to any shell command in `yolo` (which runs on the host), the GUI terminal, MCP, LSP, git,
or the browser.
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
For the files each layer reads, see [Source layers and precedence](#source-layers-and-precedence). An invalid global value is a configuration error;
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

## Custom guidance for `auto` review

`sandbox.auto_review_prompt` is optional free-form text for the reviewer that decides shell, file (outside the boundary), `web_fetch` / `browser_navigate` and `browser_upload_file` calls in `escalation_approval = "auto"`.

```toml
[sandbox]
auto_review_prompt = """
Pushing to my own forks is fine. Ask before anything touches a work repository.
"""
```

- **What the reviewer receives**: the whole fixed instruction, then a fixed statement of what the text cannot change, then the text. The text may make the model's judgments stricter or more permissive. Without it, the instruction is exactly the fixed one.
- **What it cannot relax**: the rules on secrets, on changes to the escalation or review settings (classified `critical`), and on lead-thread evidence (an agent's claim of a lead-thread approval carries no authority). All three are priority instructions to the model, not new deterministic refusals in code. Nothing here adds a dedicated refusal of edits to `config.toml`; the existing permission and boundary refusals still apply, and the text decides no code check: `critical`, `partial` and `unknown` verdicts are still refused, a review without an established purpose is refused, and the sandbox, NetworkGuard, tool policy and upload limits are unchanged.
- **Where it is read from**: only the user main `config.toml`. The same key in an included file, the project's `config.toml`, an `EVORCH_*` variable or a CLI override is discarded. The load takes the identity of the file from the descriptor it read, resolves the configured path to its real path, and records that path only if it names the same file; if it cannot, the text is not put in effect.
- **When it is not put in effect**: a value that is empty after trimming surrounding whitespace counts as unset, silently. Otherwise the text is not put in effect, with a warning log and a `Warning` diagnostic `AutoReviewPromptNotApplied` (reason and paths, never the text), when the trimmed text is longer than 4096 bytes; when the configured path no longer leads to the file that was read; or when the file's real path or its configured location lies inside a project root, an allowed directory, the setup workspace or the scratch area registered at that moment (compared as registered and, where it resolves, by real path). Hard links and non-unix platforms are not covered; without a recorded file identity nothing is put in effect.
- **When it is decided**: at core start, after the saved workspace access is declared, and after each successful shared configuration reload: every Model Settings or Config file save, **Try again**, an approved `eval_apply_config`, and a saved and approved initial routing. A failed reload keeps the previous value; a successful one that finds no usable text removes it. Nothing is re-checked between these points, and a place registered afterwards is judged at the next one.
- **What a change does**: a different effective value is a settings change, like a change of mode: a review or human approval still pending, and a Web call allowed but not yet dispatched, is refused instead of carried out. The review manifest's instruction digest covers the text. Review requests stay separate, history-less requests; the prompts, tools and cached prefixes of ordinary runs are unchanged.

## Required checks for the merge review

`sandbox.merge_required_checks` lets the operator name the checks a repository requires, so the `auto` review of a `gh pr merge` can confirm each one by name (ADR 0033, amendment 2026-12-24; #2019). Without it the review sees only the number of checks per state and cannot tell that a specific check passed. For the shell review this evidence is optional; its absence never refuses a call.

```toml
[sandbox.merge_required_checks]
"turtton/evorch" = ["macos-seatbelt", "Build (linux)"]
```

- **Schema**: a table from repository to a list of check names. The default is an empty table (no entry is written when it is empty).
- **Repository key**: matched exactly (case-sensitive) against the value of `--repo` in the run's `gh pr view`, `gh pr checks` and `gh pr merge` commands; a merge that names no `--repo` gets no list. `owner/name` or `host/owner/name`, ASCII letters, digits, `.`, `_`, `-`, at most 256 bytes, starting with a letter or digit.
- **Check name**: 1 to 100 characters of ASCII letters, digits, space and `_ . / : ( ) [ ] + @ , = # -`, without a leading or trailing space. At most 64 names per repository and 64 repositories. A value outside these limits fails the load, naming the entry by position and never echoing it.
- **What the reviewer receives**: for a repository with a list, `checks.required_checks` of the review request holds `{name, state}` for each listed name in name order. The name is the configured text, never text read from `gh` output; the state is the bucket `gh pr checks` printed for that exact name (`pass`, `fail`, `pending`, `skipping`, `cancel`; the worst one when the name is repeated) or `missing` when it printed none. Names from `gh` output that are not listed are never sent, and the per-state counts are unchanged. Without a list for the repository, the request is exactly as before.
- **Where it is read from**: the built-in defaults and the user layers (the main file and its explicit includes) only. The same key in the project's `config.toml`, an `EVORCH_*` variable or a CLI override is discarded. It is put in effect at core start and after each successful shared configuration reload; a run uses the list in effect when it observed `gh pr checks`. It changes no ordinary run's prompt, tools or cached prefix.
- **What it is not**: it never approves a merge. A missing, stale or mismatched verification, a missing final-review approval and the reviewer's own judgment apply as before.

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

For [storage.thread_retention], auto_archive_after_days and archived_delete_after_days each default to 7 days, and an independent 0 stops new processing. `closed_lane_archive_after_days` (default 1 day) is the grace period after an explicit lane close before the lane and its sidebar descendants are archived, and `0` stops archiving because of a close. Because the default for deletion changed from 30 to 7 days, existing archives from 7 to 30 days ago may become deletion targets in the exclusive phase of the next startup. An explicit setting of 30 is kept.

For `archived_temp_file_delete_after_days`, see
[storage.thread_retention](#storagethread_retention-threadretentionconfig).

PR1 does not hand auto-archive authority to the normal core (even a single core), and defers automatic archiving, attachment cleanup, and scratch hints with `AuthorityUnavailable` (during this time it does not open the DB, sidebar, or attachments, and does not take the lock). It is wired in PR2. The decision keeps no derived state and reads one family per tick directly from the canonical source. For details, see [Storage maintenance](../storage-maintenance.md#thread-auto-archive-and-online-deletion-pr2apr2b).

Maintenance backlog and future deadlines are not added to busy(). Idle exit is not suppressed merely for maintenance, and there is no separate daemon while stopped. It resumes at the next run. Shutdown / planned exit stops the retention producers, and the bridge flush / storage barrier happens after the ACK of the bounded processing in progress and the worker join. No retention commit is allowed after the barrier.

## Configuration reference

The settings are TOML, based on multiple sources, deep merge and version migration (ADR 0014).
This reference for users treats the implementation in `crates/config` as the source of truth.

### Source layers and precedence

The layers are listed from the lowest; a later layer overrides an earlier one.

1. **Built-in defaults** (`Config::default()`; every section may be omitted)
2. **User layer**: `$XDG_CONFIG_HOME/evorch/config.toml` (`~/.config/evorch/config.toml` when unset), and the files that the `include` array at its root names explicitly (in array order; see [Include](#include-additional-files-of-the-user-layer)). `config.d/` is **not read automatically**
3. **Project layer**: only `<project_dir>/.agents/evorch/config.toml` (enabled by `LoadOptions.project_dir`). Neither `config.d/` nor `include` is read
4. **Environment variable layer** (through `crates/config/src/env.rs`)
5. **CLI overrides** (highest priority; `LoadOptions.cli_overrides`)

The project layer reads only `<project_dir>/.agents/evorch/config.toml`. The old paths (`evorch.toml` and `config.d/` directly under the project) and `.agents/evorch/config.d/` are not read. The project layer accepts only `version`, `role_profile` and `sandbox.cpu_limit` (read separately, not mixed into the common settings); any other key (including `include`) is ignored with a warning. When `*.toml` files remain in `.agents/evorch/config.d/`, a warning log asks you to move `role_profile` and `sandbox.cpu_limit` into the project's `config.toml` (`include` cannot be added to a project).

`sandbox.auto_review_prompt` is the exception to this order: only the user main file sets it, and the same key in an included file or any later layer is discarded (see [Custom guidance for `auto` review](#custom-guidance-for-auto-review)).

`[github]` (GitHub intake; no release enables it yet) is read only from the user's main `config.toml` and is not part of the merged configuration. A `[github]` table in an included file (reported in the log) or in a project's configuration is ignored, so an include that sets a binding to `enabled = false` does not turn off a binding of the main file. A mistake in the section never fails loading or saving. Changing the section through a settings save needs a verified local human, and an intake thread that a binding names is reserved: it refuses new input.

The files are deep-merged in order (later wins) (`deep_merge` in `merge.rs`). A key with the same name is overwritten by the layer read later, tables are merged recursively, and arrays and scalars are replaced.

#### Include (additional files of the user layer)

When you write a lowercase `include` array at the **root** of the user's `config.toml` (before the first `[table]` header), the files it lists are read as the user layer, after the main file, in array order. `include` is an instruction to the loader and enters neither the effective `Config` nor the tool schema.

```toml
include = ["config.d/*.toml", "~/dotfiles/evorch/work.toml"]
```

- **Order**: defaults → user main file → each element of `include` (array order; a glob in ascending order of the matched file names) → project main file → environment variables → CLI. Later wins. Each file goes through version migration per file, as before.
- **Duplicates**: the same entity (after resolving symlinks) is read **only once, at the position where it first appears**. With `A, B, A`, A does not win again at the end.
- **Missing files**: if a directly named file does not exist, a warning is logged and loading continues. A glob that matches 0 files is not an error either. A wrong type (not a string), an empty element, a direct name that is not a regular file, a permission error, invalid TOML and a future `version` are errors.
- **No cycles or nesting**: naming the main file itself is an error. If an included file has an `include` key (even an empty array), it is an error. Therefore neither nesting nor mutual references occur.
- **Relative paths**: relative to the directory of the main file (not the current directory). Only absolute paths and a leading `~/` (`HOME`) are expanded. `~user`, environment variables and shell syntax are not expanded.
- **glob**: only the last file-name part can use `*` (any length, including 0 characters) and `?` (1 character). Both also match a leading dot. A wildcard in the directory part, `**`, `[...]`, `{...}` and a trailing `/` are errors. Only the regular files of one directory (and symlinks to them) are targets; it does not recurse.
- **Where it can be written**: only in the user main file. A project `include` is ignored with a warning, and its paths are not opened. Files cannot be added from environment variables or the CLI.
- **Trust**: an included file can supply settings with the same authority as the user main file (programs to run, restart targets and so on). Do not name places an agent can write to (inside a registered project or an allowed directory) or places others can rewrite. Name only trusted places.
- **Diagnostics**: the contents of included files are put neither in errors nor in warnings. A failure of a configuration that read even one included file cannot identify which file it was, so it shows only the key path (user-given names such as provider names and route names become `<name>`) and the kind (`unknown route`, `unknown field` and so on). A syntax error shows only the file name and the line and column.
- **Saving**: the GUI and typed saves write only the user main file. Included files are not rewritten. Saving, renaming and deleting a provider profile or named role profile whose edited key is also defined in an included file is refused, showing the name of the defining file. A change to `include` itself is refused before the candidate paths are opened, unless it is a locally verified operation.

**Migration**: if `config.d/*.toml` used to be read automatically, add the following line at the root of `config.toml` (unless everything is named explicitly, the guidance keeps appearing while unnamed files exist).

```toml
include = ["config.d/*.toml"]
```

If `include` already exists, do not create a second `include` line (it would be a duplicate TOML key); add `"config.d/*.toml"` to the existing array. The contents of `config.d` are neither read automatically nor migrated automatically. If the `agents` of the main file refers to routes and the like defined only in the old `config.d`, after the update the core stops at the strict load at startup (the error message carries the guidance above).

This guidance appears in the following three places.

- The warning log at startup and load: `Add include = ["config.d/*.toml"] at the top of config.toml, before any [table] to read the N file(s) in config.d that are no longer read automatically` (when `include` already exists, `Add "config.d/*.toml" to the existing include list in config.toml (do not add a second include line) to read the N file(s) ...`).
- The warning in the Config file screen: the same steps followed by `to read the N file(s) in config.d that are not read (a.toml, b.toml, c.toml and M more).`. When a directly named file does not exist, `Included file not found, so it is skipped: <path>`. At most 4 entries of at most 400 bytes each, shown separately from a `problem` that blocks saving.
- When loading fails: the same guidance in parentheses after the reason for the failure (even if the core's `load_strict` at startup stops, you can deal with it without opening the GUI).

### Root structure (`Config`)

```toml
version = 3          # schema version (currently 3; ADR 0014; a smaller or missing one goes through migration)
include = []         # user main file only. List of files to read (see "Include" above). Not part of the effective settings

[providers.<profile-name>]   # the map key is the profile name
[routing]
[panel]
[diagnostics]
[permissions]
[metrics]
[self_improvement]           # disabled by default. Candidates and local drafts only
[storage.thread_index]       # full-text conversation index (enabled by default, logical budget 512 MiB)
[storage.thread_retention]   # grace periods for automatic archiving, deletion after expiry, and deleting temporary files after archiving
[compaction.idle]            # automatic compact while waiting (disabled by default)
```

The regular `Config::load` ignores only unknown and misspelled keys, and writes config paths such as `diagnotics` (a typo directly under the root), `diagnostics.log_lvl` and `providers.foo.timeout` to the warning log. Values are not written to the log. Valid settings such as providers and routing are loaded as they are. `Config::load_strict` and the validation before saving also reject unknown keys. Both validate the merged value after deep merge and version migration.

The maps that accept arbitrary keys are only the profile names of `providers`, the route names of `routing.routes` and the keys of `panel.keybinds`. Invalid values other than unknown keys, and plaintext credentials, are errors even in regular loading.

Version migration is applied at startup (`migrate.rs`; an old version is converted to the current one, and a future version is an error).

### providers (`ProviderProfileConfig`)

| Key | Type | Description |
|---|---|---|
| `provider_type` | enum | anthropic / openai / openai-compatible and so on (the provider types defined in `crates/config`) |
| `api_protocol` | enum | anthropic-messages / openai-chat and so on (the profile selects the protocol) |
| `base_url` | string | Endpoint (openai-compatible is switched here) |
| `credential` | enum | **Reference only. Do not write plaintext values** (ADR 0008) |
| `models` | string[] | Model ids this profile provides |
| `default_model` | string | Default model when omitted |
| `edit_tool` | enum | Editing tool shown to the model (`apply-patch` / `edit`). Optional |

#### edit_tool (choosing the editing tool)

`edit_tool` can be written both directly under the profile and in a model entry (table form). The value is `apply-patch` (Codex-compatible `apply_patch`) or `edit` (string replacement); any other value is rejected even by regular loading, with the config path `providers.<profile>.edit_tool` / `providers.<profile>.models[<i>].edit_tool`.

```toml
[providers.openai]
type = "openai"
edit_tool = "edit"                      # for the whole profile
models = [
  { id = "gpt-5.5", enabled = true, edit_tool = "apply-patch" },  # the per-model setting wins
  "gpt-6-astra",
]
```

The resolution order is model entry > profile > default rule. Model IDs are matched exactly against the `id` of the model entry, and `+fast` is not treated specially (a remaining `+fast` is treated as a literal, separate model ID). The `speed` / `daybreak` attributes do not affect `edit_tool`. The default rule chooses `apply-patch` only when the provider type is `openai` or `openai-codex` and the model ID is `gpt-<N>` (a run of digits right after `gpt-` with N≥5; for example `gpt-5`, `gpt-5.1-codex` and `gpt-6-astra`), and `edit` otherwise (`gpt-4.1`, `o3`, `gpt-oss-120b`, and other types such as openai-compatible). The `gpt-` check on the model ID is case-insensitive (like the runtime's model family check, `GPT-5` is also covered). Matching against the `id` of the model entry is exact.

When a profile is saved or renamed from the GUI, a hand-written `edit_tool` directly under the profile is carried over. For the tools shown to the model, history replay, the approval policy and the file boundary, see `docs/apply-patch.md`.

#### credential (`CredentialRefConfig`, `type`-tagged, kebab-case)

```toml
# Fetch from the OS keyring (preferred)
credential = { type = "keyring", service = "evorch", account = "anthropic-personal" }
# Fetch from an environment variable
credential = { type = "env", var = "ANTHROPIC_API_KEY" }
```

#### Explicit rejection of plaintext credentials

As ADR 0014 states, credentials are not written in the config. Writing a credential-like key such as `api_key` / `api-key` / `token` / `secret` / `password` / `credential_value` directly under `providers.<profile>` or inside its `credential` table is rejected. Key names are matched case-insensitively, and `-` and `_` are treated as the same (for example, `API_Key` and `api-KEY` also match).

```toml
[providers.foo]
api_key = "sk-..."   # rejected
```

The error on rejection includes the config path (`providers.<profile>.<field>`) and remediation guidance. Replace it with one of the following reference forms:

```toml
credential = { type = "keyring", service = "evorch", account = "..." }
credential = { type = "env", var = "..." }
```

### routing (`RoutingConfig`)

An ordered list of candidate profiles per logical route. Fallback tries them from the top.

```toml
[routing.routes]
claude-main = [
  { profile = "claude-business", model = "claude-sonnet-4-5" },
  { profile = "claude-personal" },   # when model is omitted, the profile's default_model
]
```

| Key | Type | Description |
|---|---|---|
| `routes.<name>` | `RouteCandidateConfig[]` | Ordered list of candidates with `profile` (required) + `model` (optional). `speed` and `daybreak` can be given as attributes |

#### Candidate attributes (`speed` / `daybreak`)

```toml
[routing.routes]
sol = [
  { profile = "codex-personal", model = "gpt-6-sol" },
  { profile = "codex-personal", model = "gpt-6-sol", speed = "fast" },
  { profile = "codex-personal", model = "gpt-6-sol", daybreak = "blue" },
]
```

| Key | Type | Default | Description |
|---|---|---|---|
| `speed` | enum (`"standard"` \| `"fast"` \| `"ultrafast"`) | `"standard"` | Processing speed. `standard` sends no `service_tier`. `fast` is `service_tier = "priority"` (usable with `openai-responses` / `openai-completions` / `openai-codex-responses`). `ultrafast` is `service_tier = "ultrafast"` (Codex `openai-codex-responses` only) |
| `daybreak` | enum (`"off"` \| `"blue"` \| `"red"`) | `"off"` | Codex Daybreak (`openai-codex-responses` only). `off` does not send the `access_programs` key at all. `blue` sends `{"cyber": "daybreak_blue"}`, and `red` sends `{"cyber": "daybreak_red"}` |

- The member identity (`MemberKey`) has the 4 elements `(profile, resolved model ID, speed, daybreak)`; even with the same profile and the same slug, different attributes make separate fallback candidates and pin targets (the same applies in `role_profiles.<name>.routing.routes`).
- Specifying a non-default `speed` / `daybreak` for an `image_generation` model, or for an unsupported protocol, is an error at load and save.
- A candidate that the Codex catalog has confirmed as unsupported is sent no inference HTTP request, and the next candidate is tried. When it is unknown, the request is sent as specified (an intentional difference from upstream Codex).
- On 403 `access_program_not_enabled` (taken from the `rust-v0.171.0` source; not observed), only that `MemberKey` is stopped; 429 is shared per `(profile, actual slug)` across attributes.

#### Manual migration from `+fast`

The `+fast` suffix is no longer used as a speed setting. **The settings are not rewritten automatically and there is no compatibility parser**, so if you use old settings, follow the steps below manually.

1. **Merge `providers.*.models` and `default_model` into actual slugs**
   Merge the `<slug>+fast` notation in `providers.<profile>.models` and `default_model` into the actual model slug the provider receives (for example `"gpt-6-sol"`). Merge a duplicated `<slug>` and `<slug>+fast` into one `<slug>` entry.
2. **Add `speed = "fast"` to the route candidates that need it**
   In `[routing.routes.<name>]`, change the candidates that pointed to `<slug>+fast` to `model = "<slug>"` and add `speed = "fast"` (do not bulk-replace provider-specific `-fast` / `-flex` or arbitrary route names).
3. **Check named `role_profiles` and per-model setting differences**
   Update the `+fast` references left in `role_profiles.<name>.routing.routes` in the same way. Also check and merge the places where `model_tool_descriptions`, `edit_tool`, `context_window`, pricing (`input_price` / `fast_price` and so on) and `preset` had different settings for `<slug>+fast` and `<slug>`.
4. **Choose saved selections and pins again**
   If a chat selection or route pin saved in a thread points to `<slug>+fast`, choose the candidate with the new actual slug / attributes again manually.
5. **A remaining `+fast` is treated as a literal slug**
   A `<slug>+fast` left in the settings file after the migration is not interpreted as a fast speed setting; it is validated and sent as a literal name (a literal slug, with the default `speed = "standard"`).

### role_profiles (named role configurations and the per-project selection)

`role_profiles.<name>` holds a named pair of `routing` and `agents`. `default` is a reserved name and is the root `routing` / `agents` itself. The configuration to use is chosen with the root `role_profile = "<name>"` (user layer; the default for all projects) or with the project's `role_profile`. Names are `[a-z0-9_-]{1,64}`.

#### Creating a named configuration and choosing it per project

1. **Save**: with **New profile** in Model Settings, duplicate the selected configuration under another name and save it. Saving alone changes neither the root `agents` / `routing` nor the project's selection (it is not reflected in the global settings). The definition of a named configuration is in the user layer (the main file, or a file that `include` names).
2. **Select**: choose the name in **Role configuration** of Project settings. The selection is saved only in the `role_profile` key of `<project>/.agents/evorch/config.toml` (not in `sidebar.json`, the DB or the local state of the GUI). It is saved only when the revision of that file is the same as when it was read; on a conflict with another window or a hand edit, it does not overwrite the file and asks you to reload. `sandbox.cpu_limit`, comments and other keys are kept.
3. **Clear**: choosing **Use global settings** deletes that key (it does not write `role_profile = "default"`). A project with no selection follows the selection of the user layer (the root `role_profile`, or `default` if there is none), and gets the same effective values as before this feature was introduced. Clearing while nothing is selected does not create the file.

```toml
# <project>/.agents/evorch/config.toml
role_profile = "cheap"
```

- **Candidates**: the list of names defined by the user main file and the files its [`include`](#include-additional-files-of-the-user-layer) names (in name order). A configuration from an included file **can be selected**, but **its definition cannot be created, changed or deleted from the GUI** (edit the defining file; on refusal, `Role profile '<name>' is defined in <file>; edit that file instead.` is shown).
- **Unknown names**: a hand-written name that has no definition in the user layer (including a deleted one) is kept, not removed, and that project runs with `default`. Project settings shows the name and why the project runs with `default`. Only names that the user layer defines at the time of saving can be saved as a selection.
- **Where it writes**: only the root of a registered project. Clients do not pass paths. A project whose root or an ancestor of it became a link after registration, whose `.agents/evorch` is a link or not a regular file, or that lies inside the core's own config directory is refused.

#### Which runs a selection affects

A selection affects **the runs started from now on**. The selection operation itself sends no provider request and is not a prompt cache boundary.

| Run | Configuration after the selection changes |
|---|---|
| A run whose loop is alive (including one waiting idle) | Keeps the old configuration. It uses the same model reference from admission to the end, and the next request also extends the already-sent prefix |
| A run started after the change (including a child run started by a parent with the old configuration) | The configuration of the new selection |
| A run restored from a snapshot (after a core restart, resuming an archived thread, a follow-up message to a completed child, continuing a child after a question is answered) | Configured with the saved current selection, and the route pin returns to the model of that run's project. If the pinned target does not remain in the new chain, one role-chain model switch boundary occurs |
| A settings save, or **Try again** | Also reaches runs with the old configuration; they run with the saved selection (the new configuration) from the next request. All projects are covered |

Saving or clearing a selection reconfigures only that project. Other projects, trust and allowed directories are unchanged by saving or clearing the selection. There is no mechanism that fixes and saves the old configuration per run.

### panel (`PanelConfig`)

| Key | Type | Description |
|---|---|---|
| `layout` | string | Name of a panel layout preset |
| `keybinds` | map | Key → command name |

### diagnostics (`DiagnosticsConfig`)

| Key | Type | Description |
|---|---|---|
| `log_level` | string | tracing level (debug/info/warn/error) |
| `log_dir` | string? | Log output directory (the default when omitted) |

### permissions (`PermissionConfig`)

| Key | Type | Description |
|---|---|---|
| `preset` | string | Default approval policy (the basis of auto-allow / ask / deny; v01-sandbox-approval) |

### metrics (`MetricsConfig`)

| Key | Type | Description |
|---|---|---|
| `enabled` | bool | Enables downsampled metrics and the recording of the per-request usage ledger (ADR 0012) |
| `retention_days` | u32 | Days to keep the per-request rows of the usage ledger (default 90). Older rows are folded into the daily aggregate `usage_daily`. 0 disables folding |

### self_improvement (`SelfImprovementConfig`)

`[self_improvement]` is **disabled by default**. With `enabled = false` it stops completely, including candidate collection and draft generation.
Phase A handles only evidence-based improvement candidates and local packet / issue drafts, and does not create or publish GitHub issues automatically. Publishing is subject to the confirmation gate of ADR 0011.

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `false` | Enables self-improvement draft generation |
| `draft_dir` | string? | unset (`None`) | The runtime resolves it to the default location under the storage dir |
| `max_candidates` | u32 | `200` | Upper limit of the candidates kept per project (1..=10_000) |
| `evidence_max_bytes` | u32 | `2048` | Maximum bytes of evidence per candidate (256..=65_536) |
| `daily_limit` | u32 | `20` | Upper limit of new candidates created per day; the day changes at UTC (1..=1_000) |
| `duplicate_cooldown_secs` | u64 | `86_400` | Cooldown seconds before the same dedup_key is created again (60..=31_536_000) |
| `collect_diagnostics` | bool | `true` | Collect from Diagnostic events (disabled when `enabled = false`) |
| `collect_lessons` | bool | `true` | Collect from approved lessons (disabled when `enabled = false`) |

Out-of-range values are rejected at load and save even while disabled, and are not clamped. For the command that regenerates the schema, see [JSON Schema](#json-schema) below.

### compaction.idle (automatic compact while waiting)

While a conversation is waiting for input after a completed turn, this feature summarizes the history using the cache just before the prompt cache expires, so that the next request does not pay for the full text again. **Disabled by default**. Even when it is enabled, the regular `compaction.enabled = false` always wins. It does not change the meaning of the regular automatic compaction (`threshold`, `model_overrides`).

```toml
[compaction.idle]
enabled = true
threshold_percent = 40          # integer 1..=70, default 40

[compaction.idle.providers."work-claude"]
delay = 4                       # minutes. Omitted / "inherit" = inherit

[compaction.idle.providers."work-claude".models]
"claude-opus-4-7" = 55
"claude-haiku-4-5" = "off"
```

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `false` | Global switch. A change while running also applies to waiting runs (Off removes the reservations that have not fired at once) |
| `threshold_percent` | integer | `40` | Applies only when the context usage is at or above this ratio (inclusive). 1..=70 |
| `providers.<profile>.delay` | minutes / `"off"` / `"inherit"` | inherit | Time per provider (the configured profile name) |
| `providers.<profile>.models.<model-id>` | minutes / `"off"` / `"inherit"` | inherit | Time per actual model ID. `/` and `.` are not reinterpreted as separators |

- **The time is resolved** in the order model → provider → default of the provider type. Even when the provider is `"off"`, a minute setting of a model is valid. Minutes are integers 1..=1440, and `0` cannot be used instead of Off. Out-of-range values and wrong types are rejected at load and save even while disabled.
- **Defaults per type**: Claude subscription 55 minutes (because the cache marker is 1h); Anthropic API, OpenAI and OpenRouter 4 minutes (the usual 5 minutes − 1 minute; environments that use the per-model 1h cache of the API specify it explicitly); Codex subscription and the types with no basis for the cache lifetime are Off. An explicit minute setting can be set for any type, but on protocols whose wire has not been verified, **prefix reuse is unverified**. A cache hit itself is not guaranteed.
- **The time starts at the send time of the last successful regular request of that run** (not the time the response completed, nor the time waiting started). It fires only for an eligible wait (a non-archived conversation root waiting after a completed turn). After entering the wait, it **sends nothing for at least 60 seconds (an internal constant)**. The planned firing is `max(cache expiry, wait entry + 60 seconds)`; if this exceeds `cache expiry + 30 seconds`, or the expiry has already passed, that round is skipped. A timer that wakes after an OS suspend more than `delay + 30 seconds` past the expiry also sends nothing, and the reservation is removed.
- The summary is sent by appending the last assistant response and a temporary summary instruction at the end, without changing the system, tools, settings or destination of the last successful request. Even when Codex is specified explicitly, a text summary by the same model is used (ADR 0030 addendum). A response that contains a tool call, an empty or over-length response, and an abnormal termination are not treated as a success.
- **Conflict with input**: if input arrives before the history replacement is committed, the summary request is aborted and discarded without waiting, and the input is processed as usual on the old history (no separator appears). Input that arrives after the commit continues on the new history. An idle attempt does not consume the remaining count of `max_compactions_per_run`.
- **Archived threads are not covered**. Whether a thread is archived is decided by the host's `sidebar.json` (the effective state including family inheritance and lane close), not by the SQLite projection. When it cannot be confirmed, nothing is reserved. If a thread is archived while a reservation exists, the reservation is removed, and unarchiving does not replay the same reservation.
- Reservations, times and cancellation state are local to the incarnation and are not persisted. A reservation is lost when the core exits, hands off or recovers, and it is not sent late after a restart (a reservation is made only after a response newly finishes after recovery).

#### GUI (workbench protocol 20)

- **Features** (⚙ → Features): the "Idle compaction" card toggles only the global switch (default Off). While it is Off, Model Settings does not show the **Compaction** section. Saving goes through the same path as the other Features (writer lock, expected revision, strict validation, atomic write), edits only `[compaction.idle]` of `config.toml`, and applies to the running core when it is saved (no restart needed).
- **Model Settings → Compaction** is a provider → model tree; each row chooses Inherit / Custom (the minute input appears only for Custom) / Off, and the Effective column shows the minutes actually used (or off). The defaults per provider type are supplied by the core and are not computed in the GUI. The section edits only the threshold and the changed rows, and does not rewrite other settings or comments. If another client disables the whole feature after a save, an old draft is not saved. The "minutes" in the wording are the configured time since the last request, not the time since the wait started.
- **Remaining time**: only during an eligible wait for which the core has committed a reservation, the status line under the chatbox and the Agents card show `compact in 12m` (minutes, rounded up). The value is the planned firing that reflects the 60-second minimum wait, and the core sends it as `RunSummary.idle_compact_due_at` only on reservation and cancellation (there is no per-minute event). It is not shown in the thread list. The time in the GUI is for display only and is not used to decide the firing.
- **Compaction card**: each compact appears in the conversation as one card per operation that started work (keyed by run and operation; those rejected before any work by a guard, the threshold or the cut do not appear). While it works: `Compacting context…`, a spinner and the elapsed time (the GUI clock from when this window first received it; no progress percentage). A model summary shows `Summarizing context…` and the body as it is written (a retry discards the previous body). On success, the committed line is replaced with `Context compacted`, which shows the reason (automatic, manual, agent, model switch, idle) and the token counts before and after, and a closed `Details` holds the range, threshold, window, checkpoint and summary (plain text; official compaction shows only a fixed description). Idle shows a moon icon and `while idle (55 min)`, where the minutes are the configured value of the effective delay used for the firing (not the measured wait time). A failure or interruption appears only as `Context compaction did not complete`, a live element at the end of the conversation that is not kept in history; it disappears at the next committed assistant line of that run or at the start of another compaction (not at a committed line of the user or a line of another run).
- Because the protocol version was raised from 19 to 20 (the live state of compaction and the extension of committed lines), **a cold restart of the core and the GUI is required** (updating only one side is refused at the handshake).

### storage.thread_index (`ThreadIndexConfig`)

Settings of the full-text conversation index (the index of `thread_grep`, ADR 0041 Phase B). It can be set in the user / env / CLI layers; a value in the project layer is ignored (because the DB is shared per user).

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | Creating and updating the index. Even with `false`, the canonical conversations and notes are saved |
| `max_bytes` | u64 | `536_870_912` (512 MiB) | Logical budget of the index (1_048_576..=10_737_418_240). Not the physical file size but an upper limit on the logical accounting of bodies, attributes and per-block / per-run overhead (`ACCOUNTING_VERSION=2`, no FTS coefficient). When it is exceeded, runs are removed from the index starting from the oldest creation time |

Out-of-range, negative and wrongly typed values are rejected at load and save even while disabled, and are not clamped (disabling with `0` is not allowed; use `enabled = false`). At present only the type, the validation and the defaults exist, and it is not wired to the writer yet. In step 7 of ADR 0041, it is applied by mapping it to `StorageConfig.thread_index` passed to `Storage::open` at GUI startup, and changes while running are taken in by the writer's `apply_index_settings` in writer command order.

### storage.thread_retention (`ThreadRetentionConfig`)

Settings for the automatic archiving of threads, the deletion of archived threads after expiry, and the deletion of temporary files after archiving. All are `u32` days (1 day = 24 hours) and are applied at core startup. Negative, wrongly typed and out-of-range values are rejected.

| Key | Default | Meaning of `0` | Description |
|---|---|---|---|
| `auto_archive_after_days` | `7` | No new automatic archiving | Days from the last activity until automatic archiving |
| `closed_lane_archive_after_days` | `1` | No archiving because of a lane close (the close still stops the lane's PR monitoring and holds its reminders) | Days from an explicit lane close until the lane and its sidebar descendants are archived; independent of `auto_archive_after_days` |
| `archived_delete_after_days` | `7` | No new deletion commits | Days from archiving until the thread is deleted |
| `tool_body_delete_after_days` | `7` | Only the body removal is not done | Days from the last activity until the long display bodies of Tools are removed |
| `archived_temp_file_delete_after_days` | `1` | **No grace period** (it does not disable deletion) | Days from archiving until the scratch directory and the attachments of that thread are deleted |

Unlike the other keys, `0` for `archived_temp_file_delete_after_days` means "no grace period (delete at the first opportunity after archiving)". Archiving itself (manual, automatic, or a lane close, which follows its own grace period) is not delayed by it; the grace period delays only the deletion of the files.

- **Starting point**: for a regular family archive, the archive time of the family saved in the sidebar (seconds). For an archive caused only by a lane close, the time the sweep decided the archive (`close_archived_at_ns`, ns; the oldest if there are several); older closes use the archive time recorded with the close. While the family is archived, only the time of the family is used. An old archive without a time is treated as past the grace period.
- **Restore**: if the thread is restored during the grace period (unarchive, pin, lane resume), the files remain. A restore after the grace period first completes the deletion of the remaining attachments, as before. Re-archiving counts from the new time.
- **Retry**: there is no record of deadlines and no dedicated worker; the existing archive cleanup sweep and the cleanup at core startup compare the times each time. Nothing is deleted before the grace period ends, but deletion right after it ends is not guaranteed (the order of the sweep, runs in use, the core being stopped and so on).
- **cold start**: when the grace period is positive, the scratch cleanup at startup keeps the archives in the grace period (and the close archives that cannot be matched with a current close). At a startup with unprojected lane closes, or a startup that cannot read an existing sidebar, the scratch cleanup of the whole root is deferred to the next startup. The attachment cleanup at startup targets only the family archives past the grace period.
- **Deletion unrelated to the grace period**: the reclaim after a thread's deletion is committed (tombstone) and explicit disposal do not wait for the grace period.

The Features screen of the GUI has no item for it, and even when the screen saves other items, this key keeps the value in the file.

```toml
[storage.thread_retention]
archived_temp_file_delete_after_days = 1   # 0 means no grace period
```

### Network settings of Web tools

`web_tools_enabled` in `[sandbox]` is `true` by default. Setting it to `false` removes `web_search` / `web_fetch` from the Web tool list of new runs, and also refuses the calls of existing runs at run time. On the CLI, `--web-tools-enabled true|false` overrides the setting at startup.

The permission of Web tools is decided per call, not for the whole run.
If the role has `web_search` and the tool policy is auto-allow, the search runs.
`sandbox.escalation_approval` is the review mode shared by escalated shells (including the stdin / close of escalated jobs), read / grep / write / edit outside the boundary, and `web_fetch` / `browser_navigate` / `browser_upload_file` whose tool policy is auto-allow.

| Value | Decision for the target calls |
|---|---|
| `auto` (default) | The reviewer decides. Approval of serious Web risks goes to the user's confirmation; ordinary refusals and review errors do not run |
| `user` | The user's confirmation every time. An upload shows the origin of the receiving frame, the file name and the size |
| `off` | Refused every time. New URLs cannot be opened with `browser_navigate`, but searches and click / back / forward on an open page are outside this setting |
| `yolo` | No reviewer and no user confirmation. Agent shell commands run on the host, without the sandbox or its CPU quota, and `web_fetch` / `web_search` skip NetworkGuard's HTTPS forcing and link-local / CGNAT / fe80 blocking (ADR 0055). The browser and MCP network checks, the upload boundary, the 32 MiB limit, the known-credential check, the file input confirmation and so on stay in effect |

For shell calls the reviewer judges only environmental danger and actions you explicitly refused; file, web and upload reviews also compare the call with the task goal.

Even with `yolo`, a tool policy `Deny` is refused, and `Ask` in the Web/MCP scope stays a user confirmation.
The persistent approval of MCP servers, starting evaluations and applying settings, and the user's own answers to `ask_user` are also independent.
In a `yolo` run, `web_fetch` and `web_search` skip those two NetworkGuard checks on every route (review, policy `Ask`, auto-allow), decided from the call's settings after any approval wait: plain HTTP, link-local addresses (cloud metadata included), CGNAT and `fe80::/10` are reachable. The `http`/`https` scheme restriction, DNS pinning, the redirect, body size and time limits and not using environment proxies remain. The browser proxy and the MCP guard are unchanged, and other modes and eval replay keep the full guard.
NetworkGuard allows loopback / RFC1918 in every mode, and with `yolo` the reviewer does not stop such destinations or sending files that the request did not ask for. For WebResearcher, which has no shell, this becomes a new unreviewed sending path. Thread replay in evaluations keeps `off`, and only `web_fetch` specified internally by the runner gets the automatic URL review.
Each decision is recorded in a diagnostic event with the run ID, the call ID, the arguments and the source of the decision.

Network access of `shell` is requested with the command's `sandbox_access = "network"`.
The default `isolated` isolates the network. `network` keeps the filesystem isolation and allows network access for that command only, and `unsandboxed` removes both isolations.
The latter two need a non-empty reason, and the decision in the table above applies per call.

In `yolo`, every agent shell command runs on the host with the environment of the core, without the sandbox, whatever its `sandbox_access`, commands started from `run_js` included; `network` and `unsandboxed` still need a reason. A run confined to its own scratch (the Planner) stays in its sandbox, helper processes (`git_diff`, LSP, the comment checker, video, the `run_js` worker) stay sandboxed, and a run still needs its sandbox to start. A job started on the host keeps running after the mode changes; its stdin and close are judged by the mode in effect then.

Under `auto`, a `gh pr merge <n> --<method> --match-head-commit <sha>` review can see the same run's own preceding `gh pr view <n> --json …` and `gh pr checks <n>` results when they are run as two separate, plain calls just before the merge, with no other shell call in between (ADR 0033, amendment 2026-12-18).

That review can also see `evorch_final_reviews` (ADR 0033, amendment 2026-12-22). It is sent only when the CI item above exists and the merge names an explicit `--repo`, so the repository, PR number and viewed head match the merge. Its source is the current completed output of the final Reviewers registered in the same process under the merging run's parent and thread with a `review_of` basis, read from the in-memory run registry only; saved, restored, pending or incomplete runs are not sources, and an unknown candidate omits the item. A Reviewer writes one verdict line (`EVORCH_PR_REVIEW_V1 <owner/repo> <PR> <head SHA> <PRIMARY|PRIMARY_WITH_B|B> <APPROVE|REQUEST_CHANGES>`) as the last, standalone top-level paragraph of its final review, after checking the target worktree's HEAD and diff itself. Each review entry lists only the Worker ID, Reviewer ID, declared role and verdict beside the repository, PR number and head SHA, never the output text; it is not a GitHub review decision, a CI result, permission or a proof of the goal or safety. The item is separate from `run_verification` and changes neither that item nor its manifest digest; without it the payload is unchanged. If the sources change while the review is waiting (a new completion, a different verdict, an added Reviewer, or an unreadable set), the approval is voided as a context change. The procedure is in the role presets: the Orchestrator asks for the final review with `review_of`, the repository, PR number, full head SHA and declared role; the Reviewer writes the line after checking the worktree itself; the merge Worker runs `gh pr view --repo`, `gh pr checks --repo` and `gh pr merge --repo --match-head-commit` as separate foreground shell calls in that order within 300 seconds of the view. For the shell review this evidence is optional; its absence never refuses a call.

### JSON Schema

The JSON Schema generated automatically from `Config` by `schemars` is published as a versioned artifact (ADR 0014).

- **Published artifact**: [`docs/config/evorch-config-v3.schema.json`](evorch-config-v3.schema.json). The `v{n}` in the file name corresponds to `CURRENT_VERSION` of `Config` (on a version bump, add an artifact with the new `v{n}` name).
- **Regenerating**: `cargo run -p config --example dump_schema -- docs/config/evorch-config-v3.schema.json`. Generation is deterministic (byte-identical), and CI checks the drift against the checked-in artifact, so hand edits are not allowed. Running it without an argument prints to standard output.
- **Using it in an editor**: writing a schema directive at the top of the settings file enables completion and validation (taplo / the Even Better TOML extension).

  ```toml
  #:schema <relative path to this repository>/docs/config/evorch-config-v3.schema.json
  ```

  `#:schema` takes a path relative to the settings file or a URL.

### Related

- [ADR 0030: Per-role model chains and a pool of routes for the same model](../adr/0030-role-model-chains.md)
- [ADR 0008: Threat model](../adr/0008-threat-model-phased-adoption.md)
- [ADR 0014: Config architecture](../adr/0014-config-architecture.md)
- [Design rationale: Provider routing](../dev/design-rationale.md#provider-routing)
