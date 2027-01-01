# The cloud lane executor

This page describes `crates/remote-exec` (ADR 0056, U2, issue #2110): the tool executor that
runs inside a cloud lane environment, how it is placed and started, its stream protocol and
its ledger. The core does not use it yet; the core side arrives in later changes.

The layout, the protocol, the records and the gate are contracts for those later changes.
Change them deliberately.

## In short

- One connection is one provider `exec` running `evorch-tool-executor`. Its stdin and stdout
  carry JSON Lines. Standard error is never used.
- A call runs once. The environment runs one call at a time, across executors, connections
  and core restarts.
- A call's **result** and the **proof that everything it started has stopped** are two
  different facts. Only the proof (a durable `.stop` record) releases the environment.
- A missing record never means "not executed".

## Layout

Every provider `exec` starts at the environment's root and sets no working directory and no
variables.

| path below the root | written by | content |
|---|---|---|
| `project/` | the environment's builder | the project, a real directory (not a symlink) |
| `.evorch/activation.sh` | the environment's builder | optional activation script |
| `.evorch/seed/` | reserved for the U3c-3 manifest seed (archive + staging tree) | U2 never reads, writes, or cleans it |
| `.evorch/bin/<bid>/` | the installer | `evorch-tool-executor` (0555), the guard helper (0555), `guard-bundle.json` (0444), `ready` (0444, contains `<bid>`) |
| `.evorch/ledger/` | the executor | the call records and the gate |
| `.evorch/tmp/`, `.evorch/output/`, `.evorch/log/` | launcher and executor | `TMPDIR`, output artifacts, `activation.log` and `executor.log` |

Each component that matters is checked for being a symlink. A matching physical working
directory is not trusted.

`<bid>` is `sha256(sha(executor) || sha(helper) || sha(manifest))`.

### Activation contract

`.evorch/activation.sh`, if present:

- is a bash script that can be sourced under `bash --noprofile --norc`, and leaves the
  environment activated, shellHook effects included (the executor runs no shellHook itself);
- is sourced with the working directory at `<root>/project`, stdin `/dev/null`, and stdout
  and stderr appended to `.evorch/log/activation.log` (truncated first);
- must not call `exit` and must finish within 120 s;
- must be put in place atomically and hold no secret.

A non-zero status is only reported (`activation: {status: "nonzero", code}`); the executor
still starts. Without the file the status is `absent`.

The executor's shell commands get every exported variable except `_`, `SHLVL`, `PWD`,
`OLDPWD`, `CDPATH` and `EVORCH_*`. `git_diff` gets `PATH`, `TERM`, `LANG` and `LC_ALL`.
The launcher sets `TMPDIR`, `EVORCH_OUTPUT_DIR` and `EVORCH_PROCESS_GUARD_BUNDLE` last.

## Install and connect

`install(provider, env, bundle)`:

1. probes the layout and whether `ready` and the three files are there;
2. otherwise reads the published files (digest per file) and uploads only those that differ;
3. reads them back, and only when all match uploads `ready`;
4. probes again.

No exec is repeated within one install. An upload whose outcome is unknown (including an
unknown exec inside the upload) is **never sent again** and is not assumed unpublished: the
destination is read, and the install continues only if it matches. A later install starts
again from the probe.

The helper path of the manifest must be canonical (`evorch-process-guard`, or for a
development bundle `.evorch-guard/<sha256>/evorch-process-guard`) and is checked before any
file is opened.

`connect(provider, env, bundle, options)` starts the launcher script, which checks the
layout, sources the activation file and `exec`s the executor. A failure arrives as
`ConnectError::Launch` with the launcher's code (94: a directory could not be created,
95: layout, 97: the checkout cannot be entered), the exit code only when the provider
proves one, and the last 4 KiB of the two logs, which is untrusted text. The default limit
for the welcome is 120 s.

Only the guard bundle uploaded into the environment is used. If it is unusable the
connection is refused (`guard_unavailable`).

## Stream protocol, version 1

The protocol is `evorch-tool-exec`, versioned on its own (the workbench `ProtocolVersion` is
not involved).

**Framing.** UTF-8 JSON Lines. A frame is at most 32 MiB including the newline, measured
after serialisation. A line without a newline at end of stream is never acted on. An unknown
`t`, a wrong type or an over-long line is a violation: the executor answers
`fatal{protocol}` and takes no further call; the core treats the connection as dead.

**Handshake.** The core sends `hello{protocol, min, max}`. Without a valid hello within 30 s
the executor exits and leaves the ledger untouched. It answers `welcome{v, instance, root,
checkout, bid, ledger{id, damaged}, gate{status, holder, holder_state}, activation,
guard{manifest}}` or `refused{reason: version|guard_unavailable|layout|ledger_io,
supported, detail}`.

| core sends | executor answers |
|---|---|
| `call{id, tool, args, run_id, call_id, parent_call_id?}` | exactly one `result{id, outcome}` on that connection |
| `query{req, id}` | `state{req, id, state}` |
| `cancel{req, id}` | `cancel_ack{req, id, found}`; only a call of this executor can be cancelled |
| `list{req, run_id, call_ids}` (at most 64) | `listed{req, entries, complete, ledger, gate, unreadable, orphans, oversize, scan_errors, truncated}` |
| | `fatal{reason: protocol\|panic\|io}`; before any executor, `launch_failed{code}` |

`id` is a lowercase UUIDv4; `run_id`, `call_id` and `parent_call_id` are at most 256 bytes.
The executor stops reading while 64 answers are still queued.

### Outcomes

| outcome | meaning |
|---|---|
| `completed{result, stopped}` | the tool returned. `stopped: false` means the result is usable but the call is not settled |
| `cancelled{stopped, cause: requested\|exec_limit}` | stopped by a cancel or the execution limit |
| `rejected{reason}`, `busy`, `blocked{holder, holder_state, reason: held\|gate_unreadable\|gate_missing}`, `superseded` | **live refusals: the call did not run.** Only these say so |
| `duplicate{state}` | a start record of this id exists; it is not run again |

`rejected` reasons: `invalid_id`, `invalid_request`, `tool`, `operation`, `ledger_io`.

### States

| kind | state | when |
|---|---|---|
| final | `finished{result}` | durable `.stop{completed}` and a valid `.result` |
| final | `finished_unreadable` | durable `.stop{completed}`, `.result` missing, invalid or over its bound |
| final | `interrupted` | durable `.stop{cancelled}` |
| final | `not_executed` | durable `.stop{not_executed}`, written by the executor that admitted the call |
| | `running` | the call's lock is held, no `.result` |
| | `stopping{result?}` | the lock is held, `.result` exists |
| | `result_unsettled{result?}` | the lock is free, `.result` but no `.stop` |
| | `stop_unconfirmed` | the lock is free, only `.start` |
| | `unknown{reason}` | `invalid_id`, `io`, `oversize`, `contradiction`, `unsynced`, `stop_unreadable` |
| | `no_record` | none of the three records. An observation, not evidence that nothing ran |

Only `state` and live results carry a result body; `listed`, `blocked`, `duplicate` and the
gate summaries carry the state kind (and `is_error`). `listed` stops at 256 entries or 1 MiB
(`truncated`).

A result is `{content (64 KiB), is_error, images (at most 4), detail?, whole_text?
(1 MiB, only for a call with a parent)}`. `detail` holds only the continuation fields of
`read`, `exit_code`/`timed_out_ms`/`header` of `shell`, and the output artifact path. All of
it is untrusted input to the core.

## Ledger

One file per record in `.evorch/ledger/`, kept as long as the environment exists.

| record | content | bound |
|---|---|---|
| `<id>.start` | ids, tool name, instance, time (no arguments) | 4 KiB |
| `<id>.result` | the result | 31 MiB |
| `<id>.stop` | `completed`, `cancelled` (with cause) or `not_executed` | 1 KiB |
| `gate` | `{v, holder, instance, at}`; a missing `holder` key is unreadable | 1 KiB |
| `fence` | the executor allowed to start calls | 1 KiB |
| `id` | ledger identity (diagnostic) | 64 B |

A record is published by rename (`.start` by hard link) and is **durable** only after the
directory is synced; a reader syncs the directory before it takes a `.stop` as final.
Initialisation and admission are serialised by a flock (`lock`). Temporary files are held
under a shared flock (`tmp.lock`) until published, and are cleaned up only when that flock
is free. An unreadable record affects only its own id, except the gate, which blocks.

**Fence.** The last executor whose hello was accepted holds it; earlier ones answer
`superseded` to new calls. A lost welcome does not mean the fence was not taken.

**Admission** (under the flock): id and tool allowed → fence → no record of this id →
gate → `.start` durable → gate durable. The call runs only after that.

## The environment-wide gate

A new call starts only when the gate has no holder or the holder's state is final.
**Nothing else releases it**: not time, not a dead executor, not a sleep or wake of the
environment, not a failed proof. A missing gate beside records, or an unreadable one, blocks
new calls. `hello`, `query`, `list` and `cancel` keep working while the gate is held.

After an executor died, a proof failed or a call could not be proven stopped, the
environment takes no new call until it is destroyed and rebuilt (U3). Cancelling a call of
another executor is deferred (#2153).

## Deadlines and the stop proof

| limit | value | effect |
|---|---|---|
| execution limit | 3600 s from admission | the call is cancelled (`cause: exec_limit`) |
| result notice | 35 s after the return or cancel | a `result` with `stopped: false` is sent |
| stop proof deadline | 120 s after the return or cancel | the executor aborts; no `.stop` is written and the gate stays |

A call is proven stopped only when its shell jobs drained, all child processes were reaped,
all supervisor threads joined (each step judged on its own, all of them run), the call's
runtime shut down with its blocking tasks, and `.stop` became durable. PTY writer cleanup
threads hold only a file descriptor and are not part of the proof.

## Tools in an environment

`read`, `write`, `edit`, `apply_patch`, `grep`, `code_symbols`, `git_diff` and `shell`
(foreground only: no `yield_ms`, no action other than `start`). `run_js` runs in the core;
background shell jobs (#2133) and LSP (#2134) are not offered; there are no post-edit hooks
(#2135). The environment is the isolation: `sandbox_access` and `justification` have no
effect and nothing is reviewed. Only the executor binary builds tools without an OS sandbox.

Anything running in the environment can change or delete `.evorch`; the ledger does not
protect against that (a new ledger has a new id).

## The environment bundle

An environment runs three files placed together: `evorch-tool-executor` and
`evorch-process-guard` (static `x86_64-unknown-linux-musl`, mode 0555) and `guard-bundle.json`
(0444). It is a guard bundle of its own: a release distribution build of `process-guard` and
`remote-exec` with the single caller role `executor`. The guard accepts `--target` for this
recipe only, and a glibc reader refuses the bundle.

- Nix: `.#evorch-cloud-env` (x86_64-linux only). `evorch` and `evorch-core` carry it as
  `libexec/evorch-cloud-env`, that is `../libexec/evorch-cloud-env` from the directory of the
  core's real ELF (`remote_exec::install::SHIPPED_BUNDLE_DIR`). The product does not read it
  yet. `EVORCH_CLOUD_ENV_BUNDLE` is read by tests only; whether the product honours it is
  decided with the enable path.
- CI: `product-artifact` uploads `cloud-env-bundle`, and the runtime test group installs it.

By hand (`build` needs the musl std of the pinned toolchain and `musl-gcc`; the dev shell has
neither):

```sh
scripts/cloud-env-bundle.sh build "$TMPDIR/cloud-env"
scripts/cloud-env-bundle.sh verify --empty-root "$(command -v bwrap)" "$TMPDIR/cloud-env"
scripts/tests/test_cloud_env_bundle.sh "$TMPDIR/cloud-env"
```

`install --source-sha <commit> <download> <dir>` restores the modes of a downloaded artifact
and executes nothing of it before the commit and the receipts match.

## Testing

The tests run against the local test provider with the real binary and a real guard bundle:

```sh
scripts/guard-artifact.sh prepare --profile release --out "$TMPDIR/guard"
export EVORCH_PROCESS_GUARD_BUNDLE=...   # as printed above
cargo nextest run --locked -p remote-exec --features fault-injection
```

The `fault-injection` feature adds failure points, shorter deadlines (`.evorch/faults.json`)
and test tools inside the executor. No product build enables it;
`evorch-tool-executor --build-info` reports `fault_injection=false` for a normal build.

The end-to-end tests of a cloud run (`cargo nextest run --locked -p runtime --test cloud_executor`)
use the distributed bundle when `EVORCH_CLOUD_ENV_BUNDLE` names its directory. The runtime test
group of CI sets `EVORCH_REQUIRE_CLOUD_ENV_BUNDLE=1`, which fails them without it. Otherwise they
put a bundle together from `EVORCH_PROCESS_GUARD_BUNDLE` and `EVORCH_TOOL_EXECUTOR_EXE` (or build
the executor). The local provider keeps using this host's guard bundle in both cases.

## Not verified

Against a real Sprites environment: flock, hard link and fsync behaviour, the guard's
kernel features, and the cost of the fsyncs. The static bundle has not run in a real environment,
and the cost of musl's allocator is not measured.
