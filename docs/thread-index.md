# Conversation index and reindexing

The explicitly started core owns one resident thread-index worker, from bootstrap
activation through shutdown. The embedded GUI (`evorch-gui --legacy-embedded`, kept
until stage 20; the default GUI is a core client) also starts an owner; the two
processes compete for the same fenced SQLite lease, never for concurrent
index steps. Merely opening a `Storage` does not start indexing. Core, GUI and CLI
use the same durable request, lease, and step APIs; there is no separate CLI engine.

An owner without a lease retries at each heartbeat. With a live lease it settles
leftover requests after restart and after retention closes their targets, without
a new registration or a connected client. Normal shutdown and planned exit release
the lease; planned exit stops the worker at StopRequested, before the storage
barrier. A crash instead requires waiting for the old lease to expire.

The core uses the existing `cli` lease kind and a unique `core-…` owner ID because
`v27.sql` permits only `gui` and `cli`; a distinct core kind is a follow-up, not a
schema change here. Published pending reindex requests with pending targets retain
the core (`pending_reindex`). Ordinary background discovery and terminal-wait
requests without pending targets do not inhibit idle exit.

Search keyset-scans the indexed body within visible runs;
matching happens in the runtime after redaction
([#374](https://github.com/turtton/evorch/issues/374),
[PR #432](https://github.com/turtton/evorch/pull/432)).

The trigram `conversation_fts` table that once sat beside `conversation_blocks`
(about 3.1 times the body text on a real store) no longer exists: migration v88
drops it together with its three synchronisation triggers, so a block write no
longer maintains a second index. Existing databases do not shrink on disk
(`auto_vacuum` is `NONE` for them); the freed pages are reused by later writes.
The logical accounting no longer charges an FTS term (accounting version 2):
a run costs its text, attributes and fixed per-block / per-run row overhead.
Stores charged under version 1 are re-accounted in place by the existing
adjustment step (stored totals, no re-extraction), so the same `max_bytes` now admits
several times as much text as before. Runs already evicted are not revived.

If index writes are refused only because the WAL is at its limit while a reader pins it, the request is not settled immediately: the owner probes a non-blocking TRUNCATE checkpoint with bounded backoff for up to 5 minutes per request and resumes automatically; after that the pending targets settle as `capacity_wait_expired` gaps. Other capacity refusals settle as `capacity_paused` as before
([#373](https://github.com/turtton/evorch/issues/373),
[PR #433](https://github.com/turtton/evorch/pull/433)).

## Configuration

In the user `config.toml`:

```toml
[storage.thread_index]
enabled = true
max_bytes = 536870912 # 512 MiB (default)
```

These settings are used when storage opens. The GUI's `reload_config` also
applies the settings through the writer. The new limit takes effect when the
writer processes that command, not when the file is edited. A reload error is
reported to the caller; invalid settings leave the current index settings
unchanged.

Increasing the limit does **not** automatically restore evicted runs.
Reindexing them requires `--include-evicted`, and even that flag never bypasses
the logical budget or physical admission checks. Disabling the index does not
disable direct conversation reads or grep.

## Archived threads

A thread whose archive flag is set (`threads.archived`, mirrored from the GUI
sidebar) is out of the index and out of search, whatever the retention period
or whether deletion is enabled:

- When the flag turns on, the thread's runs become `evicted` with the reason
  `archived` in the same transaction as the mirror write. Their blocks stay
  until the writer's maintenance tick removes them (at most four runs per tick,
  at most 200 rows / 2 MiB per transaction, independent of the index job and of
  `enabled`). A single block above that limit is never deleted by the tick: it
  is registered in `reclaim_oversized` (family `archive-index`) and removed by
  the exclusive startup phase, which deletes it only if the thread is still
  archived. A newly saved or discovered run of an archived thread is registered
  as `evicted(archived)` without blocks.
- Whether a run may enter the index is decided from the thread's archive flag
  now (its run binding or its recorded root run), never from the eviction
  reason: the scheduler (`next_work`) and `reindex-threads` (with or without
  `--include-evicted`) skip such runs whatever state or reason they have.
- Threads archived before this version are handled by the same tick in bounded
  steps: one tick reads and updates at most about 1,000 index rows, however many
  runs a single thread has, and a persisted position (the next thread and the last
  run done inside it) lets it resume after a restart. Nothing is rewritten by the
  migration itself. Search exclusion does not wait for it.
- Every statement of the tick is a keyset range over an index, so its `LIMIT` is
  also its scan bound: archived threads are read in ID order from a partial index,
  a thread's runs in ID order from `(thread_id, run_id)`, and the runs left to
  purge from a partial index that excludes the ones handed to the exclusive phase
  (`purge_deferred`). The tick's cost therefore does not grow with the number of
  unrelated or waiting runs.
- `thread_search`, the host's thread search and the candidate lists leave out
  archived threads, **the caller's own thread included**, and so do the child
  threads in a `thread_read` overview. Reading or grepping an archived thread by
  an explicit ID still works; a deleted (tombstoned) thread does not.
- `reindex-threads --include-evicted` does not revive runs of an archived
  thread, whatever the reason they were evicted for. Unarchive the thread
  instead; only `evicted(archived)` runs return to `pending` then.

## Host thread search paging

The host's thread search keeps no state between pages: a cursor carries only a
position, so each page is computed from the threads as they are then. If a thread's
title changes while the pages are being followed, the same thread can appear twice
(for example listed as a title match, then again as a body match after it was
renamed), and a thread can also be missed. This is accepted (#1032); repeat the
search without a cursor for a consistent result.

## CLI

```sh
evorch reindex-threads [--db <path>] [--project <dir>] \
  [--since <unix-ns>] [--include-evicted] [--wait]
```

Without `--db`, the database is `<user-config-dir>/evorch-events.db`, the same
store used by the GUI. The database must already exist. This is a write command:
it can migrate the selected store and persists requests. Use a backup/copy when
validating behavior, not the original store.

`--project` resolves an existing directory to its canonical path and matches the
stored canonical project exactly. `--since` is a non-negative Unix nanosecond
timestamp (not a date string) and includes sources updated **at or after** that
timestamp. The request freezes its target revisions at submission; later runs
are not appended to it. `--include-evicted` explicitly includes evicted sources.

The command prints one JSON result:

| Status | Meaning |
| --- | --- |
| `accepted` | Another core/legacy-GUI/CLI owner holds a live lease. The request is persisted and delegated; it is **not completed**. Includes `request_id`. |
| `completed` | All fixed targets succeeded, including an empty target set. |
| `completed_with_gaps` | All targets settled, but some have reasoned gaps. The summary includes success counts, deleted-before-submission counts, and gap reasons/counts. Even an all-gap request is not `failed`. |
| `failed` | Invalid arguments, an unavailable database, or a control/persistence failure. An ID is present only after acceptance. |

If a source changes after submission, its frozen target can settle as a
`superseded` gap. In particular, deriving proven provenance for an older source
can advance its revision during the first request. The command reports that
gap honestly and does not automatically rewrite targets or submit another
request. Run a separate reindex request to process the latest revision.

`accepted`, `completed`, and `completed_with_gaps` exit successfully; `failed`
exits nonzero. Diagnostics go to stderr.

**Default output change:** while the core resident owner holds its lease,
`reindex-threads` **without `--wait` returns `accepted`**, rather than waiting for
completion. This is delegation, not a terminal success; use `--wait` when a
terminal result is required (ADR 0041 R5). Empty-target and disabled/capacity-gap
requests that are already terminal still return that terminal result. With no live owner, foreground
completion remains unchanged.

With another owner, `--wait` polls the common status API with bounded backoff
until terminal; it does not perform competing work. If that owner dies, the
waiting CLI can take over only after lease expiry, using a new fencing epoch.
With **no** owner, the CLI drives the common step API in the foreground until
terminal, with or without `--wait`; it never returns accepted-only and leaves
no hidden daemon.

Stopping a waiting process does not cancel its durable request. If no owner
remains after `accepted`, the request waits for the next core/legacy-GUI/CLI owner.
If an application externally cancels a request while the CLI waits, the CLI
prints a cancellation diagnostic to stderr and exits nonzero without fabricating
a `failed` JSON result or changing the persisted cancelled state.
Applications can diagnose this with
`StorageHandle::thread_index_request_status(request_id, now_ns)`, including its
`progress` and optional `owner`; the CLI does not invent a separate status store.
