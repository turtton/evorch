# Storage maintenance procedures

A runbook for `convert-bodies`, `compact-events`, `backfill-events`, and `vacuum` of
`evorch maintenance`, which shrink and tidy the event DB (`evorch-events.db`). The command list is
canonically defined by the USAGE of `evorch maintenance` (`crates/evorch-offline/src/maintenance.rs`).
For maintenance of task progress, see [TaskProgressed maintenance](#taskprogressed-maintenance).

## Choosing a command

- `evorch maintenance backfill-events` is a lightweight command that fills in only the `subkind` / `run_id` columns of existing events. It can also be used while the GUI/runtime is running. It does not shrink the physical size of the DB or aggregate deltas.
- `evorch maintenance compact-events` is a read-only preview by default. `--apply` is required for the actual conversion. For both preview and apply, stop every GUI/runtime/reader that uses the target DB.
- `evorch maintenance vacuum` is a lightweight command that switches the `auto_vacuum` of an old DB to INCREMENTAL exactly once ([One-time migration of auto_vacuum](#one-time-migration-of-auto_vacuum)). It does not convert events. **Use this command to shrink a DB with `auto_vacuum=NONE` (`auto_vacuum` is 0 in `evorch inspect storage --physical`)** (the full VACUUM of the switch removes free pages from the file). It does nothing for a DB that is already INCREMENTAL (2), so to merely return free pages use [`PRAGMA incremental_vacuum`](#returning-only-free-pages-while-stopped-pragma-incremental_vacuum), and to rebuild the whole DB use [a manual full VACUUM while stopped](#running-a-full-vacuum-on-an-already-incremental-db-while-stopped).
- `evorch maintenance convert-bodies` converts an old-format DB of schema 33–43 to the current format (schema 46) exactly once. The default is a read-only preview, and `--apply` performs the conversion. Until the conversion is done, an old-format DB can be opened neither by other commands nor by the GUI ([Conversion with convert-bodies](#conversion-with-convert-bodies)).
- None of them starts the runtime or model calls, and none performs an implicit schema migration (only `convert-bodies` applies a migration explicitly, as part of the conversion). compact, backfill, and `strip-task-progress-cursor` accept only a DB in the current format (schema 44: conversations in `run_messages`, provenance in `run_message_provenance`, and large events bodies as tokens). A DB in an older format is rejected with `ConversionRequired` and nothing is changed (`vacuum` is exempt because it only rebuilds the file and does not interpret conversations). Convert an old-format DB with [`evorch maintenance convert-bodies`](#conversion-with-convert-bodies) after stopping all GUIs/runtimes.

In the following, replace `$DB` with the absolute path of the DB whose target you have confirmed. The default path is `evorch-events.db` inside the user config directory.

## Committing resume intents and WAL recovery

The ACK of a resume intent means that the single writer **committed it to the WAL** with
`synchronous=FULL`. Admission with a snapshot commits the snapshot and the intent in the same
transaction. Reflection into the main DB is not guaranteed at the time of the ACK. An individual ACK can
be returned even when a reader holds an old snapshot, but reflection into the main DB is guaranteed by
quiesce completion, dispatch drain, and the `StorageHandle::barrier()` at exit, which request a FULL
checkpoint and confirm its completion. The barrier also saves any buffered usage that precedes it, and
returns a failure if the checkpoint is busy or incomplete.

**Never delete the WAL (`$DB-wal`) by hand.** On a normal exit / clean stop since `#1174`, the writer
attempts `PRAGMA wal_checkpoint(TRUNCATE)` at termination to empty the WAL, but when an external reader
remains or after an abnormal exit, unreflected commits may remain in the WAL. When making a backup too,
handle the main DB and its corresponding WAL (and the `-shm` index) as a set, and after an abnormal exit
open them with SQLite while keeping them together.
`-shm` is an index that SQLite can rebuild; it is not the source of truth for commits.

This guarantee presumes that the SQLite VFS, the OS, and the storage honor synchronization requests
correctly, and it excludes media failure, deletion of the WAL, copying only the main DB, and inconsistent
combinations made by copying files individually while running. The local-only path without a run store has
no durability guarantee either. Because failing to receive an ACK does not necessarily mean the commit did
not happen, follow the existing readback and incarnation/revision decisions before retrying. A recovered
intent alone does not authorize running the run.

## Body storage format (overview)

- **The source of truth for bodies is `run_messages` and `content_blobs`.** A run's conversation is stored in `run_contexts` (the header) and one `run_messages` row per message. Strings of 2 KiB (2,048 bytes) or more in UTF-8 are placed in the content-addressed `content_blobs`, and only a token is left in the skeleton. Blobs are compressed with zstd level 3, and the compressed form is adopted only when it is smaller (the threshold is `TOKEN_THRESHOLD_BYTES` in `body_ref.rs`, and the compression is `ZSTD_LEVEL` in `body_store.rs`). Saving writes only the messages that changed (differential save), and does not read everything back right after saving. For details, see [Conversation storage format](#conversation-storage-format-run_messages).
- **Provenance is one row per message.** Previously, the whole of it was stored in the single column `run_context_provenance.map_json` for each run. It is now split into the header and `run_message_provenance` rows.
- **Large bodies of events are tokenized too.** Of the payloads of Tool / Message / compaction events and `Lifecycle/TaskPromptPublished`, strings of 2 KiB or more are placed in the same `content_blobs` (`events.body_format`). The payload of `TaskPromptPublished` stays TEXT JSON (not zstd) even after tokenization, and the run / parent / role / agent name / skills stay in plain text. Rows saved before this change can still be read inline and are not migrated. Reading turns tokens back into bodies. `evorch inspect events --bodies refs` shows only the hash and length of a token without reading the blob.
- **The GUI does not open bodies by itself.** The local body resolver that the GUI used to have (`crates/gui/src/body/`) has been removed. The core client receives bodies through the core's protocol.
- **Old formats are not opened.** A DB with a schema below 44 is rejected with `ConversionRequired` by any of `Database::open`, GUI startup, `evorch inspect`, and the maintenance commands, and the DB is not modified ([Recovery procedures](#recovery-procedures)).

## Tool body retention period and online reclamation

The default of 7 days is the same as auto archive (setting [storage.thread_retention] tool_body_delete_after_days,
where 0 disables only the removal of bodies). Bodies not updated for a week or more are rarely referenced, and
threads that are needed can be protected with a pin / eval sample, so this easy-to-understand value was chosen.

At most 1 unit is added to the existing 5-second retention tick, and the activity of the whole canonical
thread, including the root and the child runs (input, messages, turns, and Running transitions), is checked
again. Tool events themselves do not count as activity, and whether the thread is archived does not matter.
Running threads, all threads waiting for input, unconfirmed admissions, unanswered questions (including root /
link), pins, eval samples, and attached / summary open lanes are protected. Detached lanes, incomplete goals,
and old family budget holds alone do not protect. A thread with unknown membership, an incomplete backfill,
corruption, or more than 1,024 runs is deferred without change.

The targets are only valid blob tokens whose declared length is 2,048 UTF-8 bytes or more, inside
ToolStarted.input and ToolCompleted.output/detail of body_format=1.
They are displayed as [removed by retention], and the name, ID, state, success/failure, JSON structure, and short values remain.
**run_messages, run_contexts, and checkpoints (provider history) do not change, and resume and the cache prefix are preserved.**
Blobs shared with other events or provider history and the like are not removed, so this is not a complete erasure of information.

**Archived threads (additional rule)**: A thread that is archived (both in the sidebar and in `threads.archived`) and is
none of pinned, an eval sample, a running / waiting-for-input run, an unanswered question, or an attached / summary open lane
does not wait for 7 days of inactivity; regardless of body_format, **strings of 256 UTF-8 bytes or more** inside ToolStarted.input and
ToolCompleted.output/detail (both short inline bodies and blob tokens with a declared length of 256 or more) are replaced with the same marker.
Because inline-only events cannot be found from blob references, candidates are found by
spreading the starting position by event ID at startup and then sweeping the archived (thread, run) pairs in
`thread_id, run_id` order (alternating 1 unit at a time with the existing blob-reference sweep on the
5-second tick; so that both advance even in a short run, the sweep tried first is also spread per startup).
Pin rows and thread rows without runs also count toward the budget of one search.
Only rows with uncompressed `body_format=0` and under 256 bytes can have the shortness of the body confirmed from the header.
Short inline bodies of threads that are not archived remain unchanged as before. The unit limits, the candidate
consumption that keeps a protected run from starving the following ones, and the generation update of the history
index are the same. No setting or storage format is added
(`tool_body_delete_after_days = 0` disables both).

**Retrying a failed unit and rotating candidates**: Only the continuation position (the source, thread, run, `after_event`
of the unit in progress, and the number of consecutive failures at the same position) is kept in the core's memory, and on each retry
the canonical state, sidebar, live state, snapshot, fence, and writer request are fetched again (the earlier permission is not reused).
Results are divided into the following 3 categories. The decisions about the writer, fence, and protection themselves do not change.

- **Retry** (keep the original `after_event` and increase the failure count by 1): `AdmissionChanged`, `ForegroundPending`
  after the candidate was selected, errors in canonical reading, the snapshot, identity, or the writer, `CanonicalThreadChanged`,
  and a pass with no hold or incomplete that did not advance the position. **After 8 consecutive failures at the same position
  (including the first attempt; at most 7 retries), the candidate is dropped**, and from the next tick the normal alternating search resumes.
  If the position advances, the failure count returns to 0. Ticks in which no unit was tried (no authority, failure of the first `try_lock`, and so on) are not counted.
- **Consumed as protection**: pin, running run, eval sample, open lane, unanswered question, and the idle decision (deadline not reached,
  recent activity or input). The candidate is dropped after one occurrence.
- **Consumed as other**: everything other than the above (sidebar absent or mismatched, unknown membership, exceeding the run-count or search budget,
  incomplete backfill, including unknown reasons). As before, the candidate is dropped after one occurrence.

The sweep of blob references (the idle side) keeps the IDs of threads whose protection was confirmed, at most 16 of them, in a volatile exclusion set.
It is emptied every 16 idle-side searches, on wrap of the sweep position, and on core restart; it only delays the presentation of candidates
and is never used to authorize deletion (the writer decides each time). Selection reads a window of 256 raw references in
`(event_id, blob_id)` order, skips references of threads in the set within the same call, and returns the next target. It does not apply to the archive-side sweep.
The number of references skipped in one search is recorded as `skipped_idle_refs`, and references that were passed over are picked up in the next sweep
after the protection is lifted.

While tool body retention is enabled, at most 1 line per tick is emitted at INFO to the dedicated target `thread_retention::tool_bodies`
(saved in the core's log file `core-<pid>.log`; other `thread_retention` targets are not saved). It consists of `source` (`archive` / `idle` / `none`), `stage`,
`outcome` (`advance` / `done` / `protected` / `consumed_hold` / `retry` / `retry_exhausted` / `no_candidate` /
`not_attempted`), `reason`, `attempt`, `run`, `after` / `next_after`, `changed`, and `skipped_idle_refs`, and contains
only fixed codes, numbers, and parsed run IDs; it contains no bodies, SQL, paths, or raw errors. Even for the same reason, it is
emitted every tick. At 5-second intervals that is at most about 720 lines/hour and 17,280 lines/day, and assuming 200–300 bytes per line, about
3.3–4.9 MiB/day (a rough guide that ignores the processing time of the tick). It follows the existing rotation of the core log and has no dedicated
storage quota or DB writes for logging.

One unit is at most 256 event headers, 2 MiB each of stored / expanded skeleton, and 2,000 each of old / new references.
Blob bodies are not expanded. The payload and references are updated in the same IMMEDIATE transaction.
If the admission stamp taken before reading the sidebar and live state changed just before commit, or if processing
is in progress, the whole unit is rolled back. New admissions are briefly stopped from verification to commit, and the writer queue is released between units.
Blobs whose references were dropped proceed to the GC queue through the existing trigger.
The existing maintenance, by default every 60 seconds, performs GC (256 candidates and 8 MiB / tick, single blobs of 4 MiB or less),
incremental vacuum (256 free-list pages / tick, start threshold 1,024 pages), and a checkpoint.
Unneeded pointer-map pages may be returned at the same time. It does not run an automatic full VACUUM, and it does not
necessarily bring the remainder below the threshold to zero. A DB with NONE needs the one-time migration below.

Estimated time to drain (continuous operation, 4 KiB/page, a simple calculation at the upper limits, not a guarantee):

- GC of 241,521 candidates takes about 944 ticks / **15.7 hours** (about 62.9 hours with 64 candidates). It is extended by sharing, re-enqueueing, and the byte budget.
- The existing free-list of 191,441 pages (about 748 MiB) takes **12.5 hours**, and **17.1 hours** when about 279 MiB of new space is added.
- Dropping references is the number of changed units × 5 seconds plus the candidate search. With, say, 4,229 units that is about 5.9 hours.
  The 3 stages run in parallel, but if fully serial the estimate is about 38.7 hours. The history index also needs at most 1 rebuild per changed unit.

These are estimates toward the upper side of the candidate counts obtained in diagnosis (before excluding protected items), and not a guarantee of a reduction of about 279 MiB.
Downtime, long readers, out-of-scope tokens, and additional history-index writes also affect the actual time to drain.
The synthetic WAL DB measurement of GC was 2.415 ms / WAL +90,672 bytes for 64 candidates and 3.795 ms /
+123,632 bytes for 256 candidates (once each, environment-dependent). It met the adoption condition of 50 ms / 64 MiB or less, so 256 was adopted.
The vacuum budget and threshold are unchanged.

### Returning only free pages while stopped (`PRAGMA incremental_vacuum`)

A procedure to return free-list pages in bulk, while the core is stopped, on a DB with `auto_vacuum=INCREMENTAL` (2),
without waiting for the online incremental vacuum above to drain. The following three are separate operations; do not confuse them.

| Operation | Target | Means |
| --- | --- | --- |
| Switching `auto_vacuum` | A DB that is not INCREMENTAL (0 or 1) | `evorch maintenance vacuum --apply` ([one-time migration](#one-time-migration-of-auto_vacuum)) |
| Returning free pages | A DB that is INCREMENTAL (2) | `PRAGMA incremental_vacuum` in this section |
| Rebuilding the whole DB | A DB that is INCREMENTAL (2) | [Manual full VACUUM](#running-a-full-vacuum-on-an-already-incremental-db-while-stopped) |

`evorch maintenance vacuum` is no substitute here either. For an INCREMENTAL DB it ends with "nothing to do" and
no pages are returned. Conversely, `PRAGMA incremental_vacuum` **does nothing** on a DB with NONE (the free-list does not shrink and
neither does the file). Check `auto_vacuum` first.

1. Stop the core, the GUI, the readers, and automatic restart. `evorch core stop` normally empties the WAL but does not guarantee it (if an external reader remains, the checkpoint ends with only a warning, and `Seal confirmed` does not guarantee that the PID has exited either).
   **Proceed only after confirming that the PID has exited and that the WAL is empty or absent.**
   Also confirm that no other process has the DB open.
2. Check the current state. If `auto_vacuum` is not 2, stop here and choose another operation from the table above.
   If `freelist_count` is 0, there are no pages to return.

   ~~~sh
   sqlite3 -bail -readonly "$DB" 'PRAGMA auto_vacuum; PRAGMA freelist_count; PRAGMA page_size;'
   ~~~

3. Take a backup if needed (the procedure is the same as [step 3 of the full VACUUM procedure](#running-a-full-vacuum-on-an-already-incremental-db-while-stopped): copy the main DB with `.backup`, and do not copy `-wal` / `-shm` separately).
   Pages are moved and returned, so writes go to the main DB and the WAL, but no copy of the whole DB is made. It does not need free space of several times the DB size as a full VACUUM does,
   but the WAL grows by the amount of the moved pages, so secure at least that much free space on the same volume as the DB.
4. Return the pages. With no argument, all pages of the free-list are returned; `(N)` returns at most N pages. To return all pages:

   ~~~sh
   sqlite3 -bail "$DB" '.timeout 0' 'PRAGMA incremental_vacuum;'
   sqlite3 -bail "$DB" '.timeout 0' 'PRAGMA wal_checkpoint(TRUNCATE);'
   # If the first column of the checkpoint result row (the 3 columns busy|log|checkpointed) is not 0, stop here (a reader remains).
   # `.timeout 0` prints no result. The exit code is 0 even when busy, so decide by looking at the result row.
   sqlite3 -bail "$DB" 'PRAGMA integrity_check; PRAGMA freelist_count;'
   ~~~

   `incremental_vacuum` itself returns no useful output (nothing is expected to be displayed in the `sqlite3` CLI). What you check as the result is the `freelist_count` that follows (it becomes 0, or with `(N)` it drops by about N).
   **The returned pages appear as a shrinkage of the DB file only after the WAL has been checkpointed**; immediately afterwards the WAL still holds the moved content.
   The file may already have shrunk when the last connection is closed, so confirm whether it shrank from the checkpoint result row (first column 0) and the file size.
   On synthetic DBs (one NONE and one INCREMENTAL, each with 200 pages' worth deleted) we ran the same PRAGMA with rusqlite and confirmed that the free-list of the NONE one did not change,
   that the free-list of the INCREMENTAL one became 0, and that after a TRUNCATE checkpoint the file shrank and the WAL became 0 bytes.
   This environment has no `sqlite3` CLI, so the output of the CLI itself is unverified. The size change of a real DB is not guaranteed.
5. After confirming that integrity is ok, `freelist_count` is as expected, and the WAL is empty, restart the core.
   Do not delete the WAL / SHM / maintenance lock by hand.

To return only part of the pages repeatedly, repeat `PRAGMA incremental_vacuum(N)` (`N` is 1 or more; 0 means "all pages").
Unneeded pointer-map pages are returned together, so `N` and the number of pages that shrink may not match.

### Running a full VACUUM on an already-INCREMENTAL DB while stopped

"evorch maintenance vacuum" does nothing for a DB that is already INCREMENTAL, so it is **not a substitute for a full VACUUM**.
Perform the following manually only when needed. When updating the build, do this after starting the new build once and exiting normally
(the reason is the same as [Order relative to migration](#order-relative-to-migration)).

1. Stop all cores, GUIs, readers, and automatic restart. Confirm that no other process has the DB open.
2. Check the free space of the DB, the backup destination, and the SQLite temp area (SQLITE_TMPDIR / TMPDIR).
   On the same volume, take **4 times the DB size or more** as a conservative guide. Check separate volumes individually.
3. Specify the DB and a **nonexistent, safe absolute path** BACKUP (the example is a path without single quotes).
   Store the backup, which contains the original bodies, safely. Run the following one step at a time, and stop at
   any error, busy, or integrity abnormality. Confirm that the first column of the checkpoint is 0 and that integrity is ok.

~~~sh
umask 077
test ! -e "$BACKUP" || exit 1
sqlite3 -bail "$DB" ".backup '$BACKUP'"
sqlite3 -bail -readonly "$BACKUP" 'PRAGMA integrity_check;'

sqlite3 -bail "$DB" '.timeout 0' 'PRAGMA wal_checkpoint(TRUNCATE);'
# If the first column of the checkpoint result is not 0, stop here.
sqlite3 -bail "$DB" '.timeout 0' 'VACUUM;'
sqlite3 -bail "$DB" '.timeout 0' 'PRAGMA wal_checkpoint(TRUNCATE);'
# Confirm that the first column of the checkpoint is 0 again before running the check.
sqlite3 -bail "$DB" 'PRAGMA integrity_check; PRAGMA auto_vacuum;'
~~~

4. After confirming that integrity is ok, auto_vacuum is 2 (INCREMENTAL), the retained data can be read, and the size is as expected, restart the core.
   Do not delete the WAL / SHM / maintenance lock by hand. On failure, do not restart, and keep the backup.

On synthetic INCREMENTAL / WAL DBs with the bundled SQLite, we test the SQLite backup API (the same path as the CLI's .backup),
the SQL above, retention of the free-list in the backup, shrinkage of the original DB, and the retained data, integrity, and mode.

## Maintenance command quick reference

| Purpose | Command | Section |
| --- | --- | --- |
| Investigate capacity (read-only; also possible while running) | `evorch inspect [--db <path>] storage [--physical] [--top <n>]` | [Checking capacity](#checking-capacity-evorch-inspect-storage) |
| Convert an old-format DB (only while stopped) | `evorch maintenance convert-bodies [--apply] [--backup <new-path>] [--event-batch-rows <1..100000>]` | [convert-bodies](#conversion-with-convert-bodies) |
| One-time switch of `auto_vacuum`. **Shrinking a DB with `auto_vacuum=NONE` is also done with this** (only while stopped) | `evorch maintenance vacuum [--apply] [--backup <new-path>]` | [auto_vacuum](#one-time-migration-of-auto_vacuum) |
| Return free pages of a DB with `auto_vacuum=INCREMENTAL` (only while stopped) | No dedicated command (`PRAGMA incremental_vacuum` via `sqlite3`) | [Returning free pages while stopped](#returning-only-free-pages-while-stopped-pragma-incremental_vacuum) |
| Full VACUUM of a DB with `auto_vacuum=INCREMENTAL` (only while stopped) | No dedicated command (manually via `sqlite3`) | [Full VACUUM while stopped](#running-a-full-vacuum-on-an-already-incremental-db-while-stopped) |
| Shrink events (only while stopped) | `evorch maintenance compact-events …` | [Offline shrinking](#offline-shrinking-preview--required-backup--apply) |
| Remove the obsolete cursor of TaskProgressed (only while stopped) | `evorch maintenance strip-task-progress-cursor [--apply] [--backup <path> \| --no-backup] [--no-vacuum] [--batch-size <1..256>]` | [TaskProgressed maintenance](#taskprogressed-maintenance) |
| Estimate the live retention of TaskProgressed (only while stopped) | `evorch maintenance preview-task-progress-retention` | [TaskProgressed maintenance](#taskprogressed-maintenance) |
| One-time cleanup of unanswered questions and open lanes that block archiving (only while stopped) | `evorch maintenance cleanup-archive-blockers [--config-dir <dir>] [--db <path>]` (preview) / `… --apply --plan <preview.json> --backup <path>` | [Clearing what blocks archiving](#clearing-what-blocks-archiving-cleanup-archive-blockers) |
| Expiry deletion of archived threads | Setting `[storage.thread_retention] archived_delete_after_days` (default 7; 0 disables new confirmations) | [runtime](#expiry-deletion-of-threads-runtime-startup-phase-binding-reclamation), [GUI](#expiry-deletion-of-threads-gui-startup-display-numbering) |

There is no dedicated command for expiry deletion. The default of the setting is 7 days; when the GUI starts, the exclusive phase of startup (only for a startup in which no other evorch process is running) confirms archived families whose deadline has come, and afterwards background reclamation removes the DB rows little by little. With `archived_delete_after_days = 0`, new confirmations are not made (reclamation and the maintenance of huge rows continue). Old archives that have no time become targets immediately regardless of the number of days, and pins, evaluation samples, and running families are excluded. A confirmed deletion cannot be undone. For how to start it in the GUI, the display (such as "Deletes in N days" on hover in the archive list), and notifications, see [the GUI section](#expiry-deletion-of-threads-gui-startup-display-numbering).

## Conversion with convert-bodies

`evorch maintenance convert-bodies` is an offline-only command that converts an old-format DB to the current format (schema 46) exactly once. The source is a DB of schema 33–43, and on success it becomes 46 (migration 46 only adds the PR-integration tables of ADR 0043, and there is no body conversion). It does not start the runtime or model calls.

| Source | What is converted |
| --- | --- |
| v33–v39 | Migrations 34–39 are applied first (after the backup); conversation bodies are converted to `run_messages` / `content_blobs`, provenance to rows, and large bodies of events to tokens, and the old columns (such as `run_contexts.messages_json`) are dropped |
| v40–v42 | Conversation bodies are already converted. **Provenance and events** are converted (according to the USAGE, v41 and v42 differ only by the addition of the lane ledger and memory favorites) |
| v43 | Provenance is also already converted. **Only events** are converted |
| v44 | Conversations, provenance, and events are already converted. No conversion is performed, and it ends with `already_converted: true` having written nothing. Migration 45 (lane columns) and 46 (PR-integration tables) are applied by a normal startup |

A DB older than v33 and a DB newer than the current one (46) cannot be converted and are rejected.

### Procedure

1. Stop all evorch GUIs and all evorch processes (including headless ones and readers).
2. Run the preview (the default; read-only).

   ```sh
   evorch maintenance convert-bodies --db "$DB"
   ```

   The preview requires that the maintenance lease `<db>.maintenance-lock` already exist next to the DB and that the `-wal` be empty. For a DB without a lease (a DB that has only been run by a build from before leases were introduced, or a copy made for conversion), the error tells you to create an empty file (mode 0600) first. `--apply` creates the lease automatically. A non-empty WAL is always rejected, in both preview and apply.
   Check `source_schema` / `target_schema`, `source_runs`, `required_free_space_bytes` and `space_requirements` (the free space needed on each volume of the DB, the backup destination, and the SQLite temp area), `estimated_growth_bytes`, and `analysis` (runs and events that cannot be converted, size overruns, causes why reclamation does not finish, and so on) in the JSON. If there is data that cannot be converted, the message is "preview found data that cannot be converted; --apply would refuse", and apply also refuses without changing anything.
3. Prepare free space. A guide is 4 times the DB size (for the backup and the VACUUM), and the required amount per volume is in `space_requirements`. The SQLite temp area is chosen in the order `SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`, so if the volume has little free space, point it at a location with free space.
4. Apply.

   ```sh
   evorch maintenance convert-bodies --db "$DB" \
     --backup "/secure/path/evorch-before-convert-bodies.db" --apply
   ```

   Events are converted 1,000 rows per transaction (`--event-batch-rows` accepts 1 to 100,000; however, the decoded payload of one transaction is at most 16 MiB). The backup, the per-run verification, and the VACUUM can take several minutes or more.
5. Check `integrity_check: "ok"`, `foreign_key_check: "ok"`, `vacuum: true`, `checkpoint_truncated: true`, `auto_vacuum_after: 2`, `mismatched_runs: 0`, and `unconverted_runs_remaining: 0` in the success JSON. Check the size change with `file_bytes_before` / `file_bytes_after` and the number of converted events with `events`. Start the GUI and confirm that the history is displayed, then decide how to keep the backup.

### Backup

- Before the first change, apply always creates a verified backup (`VACUUM INTO` → `integrity_check` → fsync). There is no option to disable it. The location it created is printed to stderr as `Verified maintenance backup: <path>` (it also appears in the failure report).
- When `--backup <new-path>` is given, that path is used (overwriting an existing file is rejected). When omitted, it is `<DB path>.before-convert-bodies-<unix nanoseconds>.db`, that is, created **in the same directory as the DB**.
- On Unix the mode of the backup is 0600. Because it contains the original conversations and tool outputs, keep it in a safe place. Do not delete the backup until you have started the converted DB and checked it.
- Free space is checked beforehand but not reserved. Make sure that no other process uses up the free space during the conversion.

### What the conversion does and rejects

- **A non-empty WAL is rejected.** WAL recovery rewrites the main DB before the backup, so this command does not recover it. Cleanly exit the evorch build that wrote the pre-conversion DB, checkpoint the WAL, and then run it. If a WAL remains after a conversion was interrupted, restore from the backup ([Recovery procedures](#recovery-procedures)).
- **Startup is rejected for an unconverted DB (`ConversionRequired`).** Opening a DB of schema below 44 through `Database::open` or GUI startup is rejected without changing the DB. The error says "stop every evorch process and run the conversion command (`evorch maintenance convert-bodies` …)". The same applies to `evorch inspect` and the other `evorch maintenance` commands.
- **Tombstones are reclaimed by retention before the conversion.** The rows of runs of a confirmed expiry deletion (tombstone) are removed from the DB by the existing reclamation (bounded reclamation and the reclamation of the exclusive phase) before the conversion, and are not converted. If the reclamation does not finish, the command stops. It does not choose new deletion targets and does not touch files outside the DB. The result is in `retention` of the JSON.
- **`canonicalized_runs`.** A run that cannot be restored (`restorable = 0`) is never resent to the provider, so even if the bytes of the old column differ from the serializer's output, it is saved in the serializer's key order after confirming that it is the same JSON value. For such a run, the conversation index no longer matches the snapshot hash, so the index is regenerated too. The count and run IDs appear in `canonicalized_runs.count` / `run_ids` of the JSON (in preview, `analysis.canonicalizable_runs`). In the conversion of a real DB, 51 runs were reordered. When the bytes of a restorable run differ, it does not convert and stops.
- **Verification.** Each run is converted in its own transaction, read back through a normal reader, and compared byte for byte with the old column before commit. Provenance is compared as a typed map, and events as JSON values. Finally, the old columns are dropped, the schema is compared with that of a new DB, VACUUM (`auto_vacuum=INCREMENTAL`), WAL TRUNCATE, and `integrity_check` are performed, and then `user_version` is set to 46. Publishing is the last write, so a DB that stopped midway is rejected by a normal startup.
- Re-running on an already converted DB writes nothing (`already_converted: true`).

## Measurements

Measurements on a real DB (values observed in operation, which cannot be reproduced from code or tests).

- **Conversion v33 → v40 (conversion of conversation bodies).** The file size was +11.5%. This is the result of prioritizing a reduction in write volume (differential save); reducing the size is not the goal.
- **Tokenization of events.** On a copied DB it went from 2.45 GB to 2.27 GB (about 7% smaller).
- **Tokenization threshold.** 2 KiB (strings of 2,048 bytes or more in UTF-8). Strings shorter than this remain in the body.

These are values for a specific DB, and the size change of other DBs is not guaranteed. The `estimated_growth_bytes` of the preview is an estimate of the upper bound of growth before the VACUUM, not the final size. Check the shrinkage with `file_bytes_after` after the conversion and `freelist_bytes` of `evorch inspect storage --physical`.

## Recovery procedures

### Failed or interrupted conversion (`convert-bodies`)

The conversion has no resume. The report on stderr on failure shows the stage that failed (`input` / `lock` / `analyze` / `backup` / `migrate` / `prepare` / `prepare_events` / `retention` / `convert` / `provenance` / `convert_events` / `verify` / `drop_column` / `vacuum` / `publish`), the run, the `reason` (`mismatch` / `sqlite` / `io` / `refused`), the number of converted runs, and the path of the verified backup, and ends with one of the following.

- **"the database was not changed".** A failure before the backup (rejection by preview, data that cannot be converted, insufficient free space, in use, a non-empty WAL, and so on). The DB has not changed. Remove the cause and run the same command again.
- **"the database was changed".** A failure after the backup (an interruption by a process kill or a power outage is treated the same way). Do not use the changed DB as a starting point, and even if it looks like an old schema, restore **only from the backup made before the conversion**.
  1. Keep all evorch processes stopped, and do not start with that DB.
  2. Move the main DB and `-wal` / `-shm` together to a safe place for inspection.
  3. Copy the verified backup to the DB's path (do not combine it with an old `-wal` / `-shm`).
  4. Check the owner and mode.
  5. Preview `convert-bodies`, specify a new `--backup` path, and run `--apply` again.
  6. Keep the first backup until you have started the converted DB and checked it.

  Do not bypass the exclusion by deleting or recreating `.maintenance-lock`.

### Startup rejection (`ConversionRequired`)

The GUI, `evorch inspect`, and the maintenance commands stop with "the database (schema version N) uses the old conversation storage (…)" when the DB is below schema 44 or in a form where a conversion stopped midway. The DB is not changed by this error.

- If it is simply an unconverted DB, stop all evorch processes and preview → `--apply` `convert-bodies` as in [Procedure](#procedure).
- A DB whose detail is "an interrupted conversion" is the trace of an interrupted conversion, so restore it from the backup by the "the database was changed" procedure above and redo the conversion.
- For `SchemaTooNew` (the DB's schema is newer than this evorch supports), open it with a newer evorch.

### Restoring from a backup

The same as steps 1–4 above. Do not copy only the main DB of a running DB and treat it as a "backup". Do not lose the original file or the first backup by overwriting. The restored DB remains in its pre-conversion schema, so GUI startup is rejected with `ConversionRequired` until `convert-bodies` is run again. Restoring from the backup of `compact-events` / `vacuum` follows the same procedure ([Interruption, re-run, and restore](#interruption-re-run-and-restore)).

## Online column backfill

```sh
evorch maintenance backfill-events --db "$DB" --batch-rows 1000 --max-rows 50000
```

Check `converted` / `reattributed` (filling in `run_id` for Orchestrator events that had no run attribution) / `undecodable` / `batches` / `remaining` in the JSON. You can repeat until `remaining` becomes 0. Omitting `--max-rows` targets all unprocessed rows, and specifying 0 converts nothing and returns only the remaining count. `--batch-rows` is 1–100,000, default 5,000.

A passive checkpoint is performed after each batch commit, but if a long-running reader holds an old snapshot, the WAL can keep growing. Monitor free space and reduce the amount processed if needed. Even when it fails because of a write conflict, completed batches are kept, and re-running processes the rest. For a DB under offline maintenance, a shared lease cannot be acquired and execution is refused.

## Offline shrinking: preview → required backup → apply

1. Confirm the absolute path of the target DB, and stop all evorch GUIs/runtimes and the readers of that DB. A normal exit checkpoints the WAL. A preview with a non-empty WAL is rejected before opening SQLite, to guarantee that it is read-only. It is also rejected when there is no existing `.maintenance-lock`, so start and exit the current evorch normally once beforehand.
2. Run the preview.

   ```sh
   evorch maintenance compact-events --db "$DB"
   ```

   `--batch-rows` is 1–100,000, default 1,000 (the default differs from that of backfill). `sidebar.json` is read, read-only, from the same user config directory as the GUI. If you use a different GUI state or are verifying a copy of the DB, specify the same `--sidebar "/secure/path/sidebar.json"` for both preview and apply. User input already sent that lives outside the DB also affects the display order of the history, so its times are used as aggregation boundaries. If the sidebar cannot be identified, read, or parsed (including exceeding the 64 MiB limit), time differences are not guessed; delta aggregation is disabled and a warning is shown on stderr and in the JSON. The other deletions, codec compression, and accounting repair can continue. Check the state with `delta_aggregation_enabled` / `sidebar_boundary_count` / `warnings`.

   `before` / `after` are real snapshots, so they remain identical in a preview. For per-kind row counts after the conversion, see `projected_event_rows`. Check each stage's `input_rows` / `output_rows` / payload bytes, the compression sample, `backfill.remaining`, `oversized_rows`, and `required_free_space_bytes`. The compression sample of events covers the plaintext payloads that survive after deletion and aggregation are virtually applied (including values that exceed 2 KiB through the aggregation of small deltas). The events estimate is based on at most 1,000 values and does not guarantee the final physical size of the DB. Conversations (`run_messages`) are already compressed when saved, so compact does not rewrite them (the JSON fields `context_compression` / `compressed_context_values` have been removed).
3. Prepare free space of at least the preview's `required_free_space_bytes` (4 times the maximum considering the original DB, logical pages, and sidecar sizes) on the DB and on the backup destination. A conservative 4× check is also applied to a backup destination on a different volume. The check does not reserve capacity, so make sure that no other process uses up the free space during maintenance.
4. Specify a new backup destination and apply.

   ```sh
   evorch maintenance compact-events --db "$DB" \
     --backup "/secure/path/evorch-before-compact.db" --apply
   ```

   Omitting `--backup` uses a new file made by appending `.before-compact-events-<timestamp>.db` to the DB path. Overwriting an existing file is rejected. There is no option to disable the backup. `VACUUM INTO`, `integrity_check`, and fsync are completed before the source is converted, and the verified path is printed to stderr. On Unix, the mode of a new backup is 0600. Because the backup contains the original conversations, tool outputs, and so on, keep it in a safe place.
5. Check `integrity_check: "ok"`, `vacuum: true`, `checkpoint_truncated: true`, `after.unbackfilled_rows: 0`, and `auto_vacuum_after: 2` in the success JSON. Record the counts per kind, the file size, and `elapsed_seconds`, check the history display in the GUI, and then decide how to keep the backup.

## One-time migration of auto_vacuum

A new DB is created with `auto_vacuum=INCREMENTAL` (2), and the running writer returns the free pages after deletions to the filesystem little by little. DBs created before that remain at `auto_vacuum=NONE` (0), where even after rows are deleted the pages are merely reused inside the DB and the file does not shrink. SQLite can reflect a mode change only with a full VACUUM, so it is not done automatically at startup. A normal startup, when it opens a NONE DB, emits a warning log once per process and points to this procedure.

`compact-events --apply` sets INCREMENTAL right before the VACUUM, so running it also completes the migration (`auto_vacuum_before` / `auto_vacuum_after` in the JSON). When no event conversion is needed, as with an already compacted DB, use `vacuum`. The means of shrinking a NONE DB is likewise one of these two.

### Order relative to migration

The maintenance commands do not apply migrations. The migration of a new build (for example, dropping `conversation_fts` in v88) and the release of inactive resume intents at startup (the copies of provider messages and compaction) are performed **at startup** of that build. For a NONE DB, the pages these free are merely reused and the file does not shrink. If you ran `vacuum` first to make it INCREMENTAL, pages freed later are returned little by little by the online incremental vacuum (by default at most 256 pages every 60 seconds). To shrink at the same time as updating the build, follow this order:

1. Stop the old core.
2. Start the new build once (the migrations are applied) and exit normally.
3. Run `evorch maintenance vacuum` of the new build (go as far as `--apply` in [Migration procedure](#migration-procedure), so that you do not stop at the preview).
4. Start normally with the new build.

`vacuum` rejects with `unsupported maintenance schema` when the DB's `user_version` is above the latest schema of the binary being run. The `vacuum` of an older build cannot be used on a DB opened by a build with a newer schema. `evorch` runs the `evorch-offline` located in the same directory as its own executable (it does not search `PATH`). Therefore the `evorch-offline` of the same build as the `evorch` executable you use is needed in the same directory.

### Migration procedure

1. Stop all evorch GUIs/runtimes and readers. The prerequisites are the same as for compact-events (the preview needs an existing `.maintenance-lock`; the schema must be at most the latest of the binary being run, as above). In addition, a DB where a non-empty `-wal` remains is rejected for both preview and apply (for example, after an abnormal exit). The decision could change depending on the content of the WAL, and SQLite's recovery rewrites the main DB before the backup. Start evorch once, exit normally, checkpoint the WAL, and then run it again.
2. Check the current mode and the required free space with the preview (the default, read-only).

   ```sh
   evorch maintenance vacuum --db "$DB"
   ```

   If `auto_vacuum_before` is 0 (or 1), it can be migrated. If it is 2, it is `already_incremental: true` and nothing is done. The mode decision is made only through a read-only connection, and the preview, and `--apply` against mode=2, do not create, modify, or delete the main DB, `-wal`, or `-shm` (a writable connection and a backup are used only when the migration is needed).
3. Prepare free space of `required_free_space_bytes` (the same as compact-events: 4 times the maximum of the original DB, logical pages, and sidecars) on the DB and on the backup destination. Apply checks the DB's volume and the backup destination's volume each against this value, and after creating the backup it re-checks the DB's volume against half the value (2 times). SQLite's VACUUM also creates temporary files in SQLite's temp directory (in the order `SQLITE_TMPDIR`, `TMPDIR`, `/var/tmp`). The command does not check this area. If the temp on a volume separate from the DB is small, point `SQLITE_TMPDIR` at a location with free space.
4. Apply.

   ```sh
   evorch maintenance vacuum --db "$DB" --backup "/secure/path/evorch-before-vacuum.db" --apply
   ```

   As with compact-events, it creates a verified backup (`VACUUM INTO` + integrity_check + fsync; `<DB>.before-vacuum-<timestamp>.db` when `--backup` is omitted; the backup cannot be disabled), then sets INCREMENTAL, performs a full VACUUM, a WAL TRUNCATE, and an integrity_check. The VACUUM takes minutes or more depending on the DB size and disk speed.
5. Check `auto_vacuum_after: 2`, `integrity_check: "ok"`, `vacuum: true`, and `checkpoint_truncated: true` in the success JSON. Check the size change with `file_bytes_before` / `file_bytes_after`, and confirm that the warning log has disappeared after startup.

If the DB's mode did not become 2 because of a failure or an interruption, the data is unchanged (VACUUM is atomic) and the backup remains. The same command can be run again. Re-running on a DB whose mode is 2 does not perform a backup or a VACUUM.

## Conversions and retention contract

The order of apply is fixed:

1. Fill in the unbackfilled columns with `Database::backfill_event_columns`. Undecodable rows are left as `subkind=''`.
2. Delete SubscriberLagged and RunProgress.
3. Aggregate MessageDelta per run and per response boundary.
4. Aggregate ReasoningDelta with the same attribution and boundary rules.
5. Delete only the expired rows of Provider's RequestCompleted / FirstTokenObserved / CacheReuseObserved.
6. Compress the plaintext columns of Tool / Message / Compaction payloads and run_contexts using the decision shared with the existing codec and the writer. Values under 2 KiB, values that do not shrink when compressed, AgentMessage, and Tool payloads attributed by payload, such as approvals, stay in plaintext. However, the writer tries compression from 256 B for `ToolStarted` / `ToolCompleted` payloads, so rows of 256 B or more and under 2 KiB written by a new writer can be BLOB from the start. The candidates of compact are, as before, only TEXT rows of 2 KiB or more, and existing small Tool rows are not converted.
7. Recompute the event bytes per session and per day and `sessions.total_event_bytes`.
8. Set `PRAGMA auto_vacuum=INCREMENTAL` and VACUUM, and verify that `auto_vacuum` has become 2. Then perform a WAL TRUNCATE and an integrity_check.

By default it keeps what is displayed. MessageDelta is not deleted wholesale. Because the current GUI reader uses the position of the first delta as the display position of the completed body, the bodies are concatenated in the same MessageDelta format and the leading ID / metadata is kept. Completed and incomplete responses are handled in the same format, and the display order is not moved across reasoning or tool boundaries. The contents of MessageCompleted / MessagePart are not changed.

Aggregation is at most 64 KiB with JSON escaping and UTF-8 taken into account, and splits at the boundaries of the original rows. It does not cross the boundaries of date, schema, session, run, and response, or a stable ID window that limits the amount of processing. Because notifications such as the end of a child run are also delivered to the root's thread, boundaries are not guessed from run attribution alone; the aggregation of all runs is split by stored events other than the target deltas (excluding non-display noise that will be deleted and expired Provider observations). Interleaved records of deltas of the same kind from different runs can be aggregated. An existing single row over 64 KiB is reported in `oversized_rows` with its decoded body and ID kept, without reassigning IDs. The existing SecretGuard is also applied to the aggregated body, so secrets cannot escape inspection by being split. On an inspection failure, that group is not rewritten and an error occurs.

The sidebar's history times are matched against the replay order of all events, and the aggregation of all runs is split at the positions where the GUI inserts user input. All `user_messages[].at`, including legacy input without status and the like, are used as conservative boundaries, and the conversation body is not kept in the analysis result. The sidebar itself is not rewritten. Known constraint: an extreme history where wall_clock is non-monotonic and only deleted events cross the time decision for input insertion is outside the scope of display-order preservation.

The default for Provider retention is 90 days. It can be changed with `--provider-retention-days N`, and 0 disables expiry deletion. RequestStarted, which is needed to decide history restoration, is always kept. Match the settings between preview and apply, and note that rows near the boundary time may change as to whether they are targets as the execution time advances.

`--delta-mode delete` is an explicit destructive opt-in. It deletes not only ReasoningDelta but also MessageDelta including incomplete bodies. A warning that the reasoning display and incomplete bodies are lost is shown on stderr. Do not specify it for ordinary shrinking.

## Interruption, re-run, and restore

An aggregation group updates the first row and deletes the following rows in one transaction, and the other stages also commit per batch. In addition to the daily and per-session trigger accounting, the differential update of `sessions.total_event_bytes` is performed inside the same transaction as each rewrite, so even if a later stage fails, accounting that was correct is not left inconsistent in an intermediate state. The final recomputation also repairs existing accounting drift. If interrupted, do not restart evorch until done, and run again with the same settings. If the explicitly specified backup destination already exists, specify another new path or use the default timestamped path. Keep the first backup until all stages succeed. Note that a new backup made after partial processing preserves that partially processed state.

The data conversion is re-runnable and idempotent, but the backup creation, VACUUM, and inspection of each apply are performed every time. "No change" means there is no additional logical conversion; it does not mean zero writes or that no backup is needed. Do not bypass the exclusion by deleting or recreating `.maintenance-lock`.

When restoring too, stop all connections, move the current DB and WAL/SHM to another safe place, and then copy the verified backup to the main DB path. Do not lose the original file or the first backup by overwriting. Check the owner and permissions, check soundness and the history, and then return to normal operation. Do not copy only the main DB of a running DB and treat it as a "backup".

## Checking capacity (`evorch inspect storage`)

To investigate before and after shrinking, or bloat, use the read-only `evorch inspect [--db <path>] storage [--physical] [--top <n>]`. It can also be used on a running DB.

- **It does not modify the main DB.** It opens the DB read-only and has also disabled the checkpoint at connection close, so even if a non-empty WAL remains, nothing is written back to the main DB. It performs no migration either.
- **Files that may be created.** `-wal` / `-shm` are created and used by SQLite, as with other readers (such as the GUI). It also creates the maintenance lease `<db>.maintenance-lock` (empty) if it does not exist yet.
- **Consistency.** The whole aggregation is done in a single read transaction, so even if the writer commits or checkpoints during the aggregation, the result is a single committed snapshot as of the start.
- **It does not block GUI startup.** The lease is taken as shared, so it coexists with a running evorch and with an evorch that starts afterwards.
- **It does not coexist with offline maintenance.** If maintenance holds the lease exclusively, it is rejected with `database is under offline maintenance` without reading anything. Conversely, maintenance cannot be started while an inspection is running (the maintenance side fails with "in use").

- The default (logical aggregation) finishes in a few seconds even for a large DB. It returns `files` (bytes of DB/WAL/SHM), `tables` (row counts per table and the total length of string/BLOB columns), `events` (row counts and payload bytes per kind/subkind; rows whose `subkind` has not been filled in are `(unbackfilled)`), `run_contexts` (`messages` is the plaintext bytes of the header plus the stored bytes of `run_messages.skeleton` and the number of compressed message rows; `checkpoints` is the value of the header), `conversation_index` (`charged_bytes` per state), and `threads` (counts of active/archived).
- `attribution` splits events, run_contexts, and the conversation index into `active` / `archived` / `orphan` (the run cannot be resolved to any thread, or the resolved `threads` row does not exist) / `unattributed` (no `run_id`). The attribution of a run is resolved by the same rules as the GUI's thread display (the bindings of `thread_runs`, the run name `chat:<Role>:<thread>`, the root run recorded by the thread, and following the parent links of the saved context and the usage ledger), and each row is counted in exactly one thread. `top_threads` shows, by `thread_id`, the top `--top` threads (default 10) by the total bytes of events, run_contexts, and the index.
- `--physical` is opt-in and slow. It adds the page size per table and index from `dbstat` (the shadow tables of FTS are aggregated into the virtual table), `page_size`, `page_count`, `freelist_count`/`freelist_bytes`, `auto_vacuum`, and `user_version`. `freelist_bytes` and `unused_bytes` are a guide to the room that shrinking can reclaim.

## Conversation storage format (`run_messages`)

A run's conversation is stored in `run_contexts` (the header: the configuration, the checkpoint list, and various projection columns) and
one `run_messages` row per provider message. String values of 2 KiB or more are placed in the content-addressed
`content_blobs` (zstd, adopted only when smaller), and only a token remains in the skeleton. Saving
writes only the messages that changed, and unchanged messages need only the reading of their metadata (`id`, `ordinal`,
`msg_sha256`). Reading turns tokens back into bodies and concatenates them with the same
serialization, so the result matches the saved JSON byte for byte.

- **Old formats are not opened.** A DB with a schema below 44 (below schema 40, conversations are in the `messages_json` column) and the midway state of a conversion that
  stopped with the old columns still present are rejected with `ConversionRequired` by `Database::open`, a read-only connection,
  `evorch inspect`, and the maintenance commands alike, and the file is not modified.
- **`config_json` is stored normalized.** It has the same content as JSON, with the keys in dictionary order.
  The contract of byte-for-byte matching of the messages and the checkpoint list is unchanged.
- **Investigation.** `evorch inspect run <run-id> --full` resolves and returns the bodies.
  `--messages <from>..<to>` restores only a range, by stored-order number (including System messages; separate from the provenance numbers).
  `evorch inspect check-bodies [--verify]` checks, in addition to the match between the reference table and the tokens,
  the message sequence numbers, counts, lengths, and hashes, and the projection columns of the header.
- **Wait reason.** The `recorded_state` of `evorch inspect run` returns the phase recorded by the latest `AgentRunStarted` /
  `AgentRunStateChanged` event of that run, in descending order of `events.id`. When the phase is Waiting,
  `waiting` holds a typed reason (wait tool / delegate / blocking question / after turn completion / other input boundary), and
  `recorded_at_ns` is the time of that event (the start of the wait). The `reason` of Waiting is always null.
  A Waiting from before reasons were recorded becomes `waiting_unrecorded: true`. This is a value recorded by the log, and
  not a query of the current state of the process.
- **Deletion.** Reclamation of archive deletion removes `run_messages` before the header. One transaction is
  at most 500 rows, 4 MiB of skeleton, and 2,000 reference rows; a single item that exceeds this is sent to the exclusive phase, and that run's
  header is also removed in the exclusive phase after its children.

## Expiry deletion of threads (storage foundation)

The storage-side foundation (schema v35) for deleting archived threads after their deadline.
The online confirmation of the normal core is handled by the bounded engine of PR2b described later. The staging/`retention_finalize` below describes the existing low-level maintenance API, and is not used for new confirmations at core/legacy startup.
"When to confirm" (the tick after activation, the writer authority, and the settings) is the responsibility of the runtime/host,
and here only the contract that storage provides is described.

- **The tombstone is the only irreversible boundary.** `Database::retention_finalize` commits, in one transaction, the
  `thread_tombstones` / `run_tombstones` / `task_tombstones` of a family
  (the tree of fork / rewind / escalation, and its threads, runs, and tasks), `reclaim_jobs`, and the deletion of
  `threads` / `thread_runs`. There is no abort after commit. A family is not split. The closure follows all of
  the relations between threads and runs (lineage, bindings, the canonical run→thread rule including the
  `chat:<Role>:<thread>` name, delegation, the usage parent, and escalation), and a cycle, exceeding `MAX_RUN_LINKS`, or reaching
  something already tombstoned results in `FamilyUnresolved` and is not confirmed. The exploration (`retention_explore`) saves a work list in `retention_staging`
  and progresses across startups. The relations of each node are a sequence of edge queries delimited by rowid, and because the stopped position
  (the query number and the last rowid) is saved in the work item, it can stop on the budget even in the middle of one node, and
  one call does not read beyond the budget (except for the at most 65 links of the canonical thread resolution of a run).
  The whole call is one transaction, and if it fails the last resumable state remains. The
  fixed-point check just before confirmation re-reads the same edges within the budget. If the family has grown since the exploration, the result is `Stale` (the increment is
  put into staging), and if the budget is used up, `OverBudget` (nothing is changed). The number of rows an unchanged family
  needs is the same as the number of rows the exploration read, so `retention_finalize_budget` returns a budget with
  some margin added. A family that has grown completes in a finite number of tries if it is retried with the budget doubled by `FinalizeBudget::doubled`.
  A family that the exploration judged `FamilyUnresolved` has its staging discarded, but its members and the reason are left in `retention_unresolved`
  (rebuilt on every exploration), and the display-oriented `retention_schedule` returns that reason as "on hold" (it does not say "scheduled for deletion at next startup").
- **The decision input is the sidebar.** `RetentionInput` carries the
  sidebar that the caller read after acquiring the exclusive lock. The `archived` / `pinned` and revision columns of the DB's `threads` are a mirror,
  used for search exclusion and display, and not used for decisions. A series whose revision is NULL (uninitialized) is
  synchronized initially from the sidebar, and the archive time is not renewed at that point. If values differ at the same revision,
  the protective side (archived / pinned) is taken. The runtime writer does not change these columns.
  The host (GUI) assigns and sends a revision for every edit of archive / pin (the revision of `ThreadUpsert` is required, and
  a record from before numbering has generation 0 and no time). A higher revision replaces, a lower one is ignored, and if values differ at the same revision
  the protective side is taken. The unnumbered path (the `archive_unnumbered` / `pin_unnumbered` columns) was
  removed in v38.
- **Meaning of the budget.** `ExploreBudget` / `FinalizeBudget` limit only the number of newly read edges, not the total I/O of one call.
  Re-attaching staging rows when merging two families, deleting staging when a family is discarded (unresolved, or the feature disabled), and
  reading out the member list of an explored family are proportional to the amount of staging accumulated earlier. Call them only in the exclusive phase
  at startup (a separate allowance from the fixed-size transactions of normal reclamation).
- **Exclusions.** A family is not confirmed if it has a pinned member, an evaluation sample (`eval_samples`), a safety hold that the caller passes per thread (`SafetyHold`;
  previously the threads held by an owner (`owner_blocks`) went here, but owner holds were removed in PR 20), or a member that is not due, not archived, or unknown to the sidebar.
  `archived_delete_after_days = 0` makes no new confirmations (staging is discarded and
  the mirror is synchronized). A legacy archive without a time is `Immediate` (due immediately).
  Until the attribution completion of `event`'s `run_id` / Orchestrator (the second target of backfill) finishes,
  both exploration and confirmation stay at `Exploring`.
- **How it looks after confirmation.** Readers (`thread`, `threads_in_project`, `thread_children`,
  `thread_of_run`, `runs_of_thread`, `run_context*`, `events_for_runs`, event scans,
  the ledger, host input receipts, review evidence and lineage, assistant references, user questions,
  thread starts and evaluation samples, reference resolution of the index, the events and run of `evorch inspect`, agent messages, tasks, candidates of conversation search, and context reads for learning) do not return tombstoned rows even before reclamation.
  Only what is intentionally kept continues to be returned (usage, learning records, the physical aggregation of `storage`, the legacy `messages` / `agent_runs`, and `persisted_run_ids`, which returns reserved IDs).
  Tables that have both an owner and a root (questions, host input receipts, review evidence, thread starts) do not return a row if either has been deleted.
  Binding a question of a deleted run to a living run is also rejected.
  Writers are rejected with `StorageError::Tombstoned` (events; the recorder counts them in `skipped_tombstoned` and
  does not retry) or with the ABORT of a fence trigger. The fence stops only INSERT and the
  UPDATE that "returns to alive", and always allows DELETE. The Orchestrator
  snapshot of events (per thread) is rejected not by SQL but by the writer on the Rust side.
- **Reclamation.** `StorageHandle::reclaim_step` advances the cursor of `reclaim_jobs` and deletes a bounded amount per transaction
  (events 500 rows / 4 MiB, small tables 500 rows, the ledger and todo scan 2,000 rows,
  the index 200 rows / 2 MiB). The deletion and the update of the cursor and counters are in the same transaction, and
  after an interruption a re-run processes only the rest. If nothing is pending, nothing is written.
  A single row that exceeds the budget of a normal step (a `run_contexts` over 4 MiB, `thread_start_states.diff`
  or a captured file, an event, an index block over 2 MiB) is not passed implicitly but registered in `reclaim_oversized`
  (the size is that of the one row; other rows of the same run / capture are not read), and in the exclusive slot at startup
  `Database::reclaim_oversized_step` deletes it one bounded batch at a time (index 200 rows / 2 MiB, captured file 500 rows / 4 MiB,
  or just the one oversized row). A registration with something remaining is not removed, and the next call continues. Even with a small budget
  at least 1 batch is done. `rows` / `stored_bytes` and the job's `reclaimed_*` count only what was actually deleted.
  A failed row keeps its registration. The termination of the index (the update that makes a run's pending request targets a gap) is also included in the row budget of the same batch, and
  until it finishes, the run's index rows do not become `deleted`. The next registration is chosen from the index in `stored_bytes` order,
  one call looks at up to 256 registrations, and if the leading registrations are all deleted it returns `rows == 0` with
  `remaining > 0`. The termination condition is always `remaining == 0`. The counts returned by `reclaim_step` / `reclaim_oversized_step`
  (`jobs_*`, `oversized_pending`, `remaining`) are capped at 1,000 and do not read in proportion to the number of jobs or registrations. Runnable jobs and jobs waiting for exclusivity are fetched
  separately with the `waiting_exclusive` column and a dedicated partial index. A request target made into a gap is an "updated row" and is not counted in `rows` / `reclaimed_rows`.
  Tasks and links follow the tombstones with a cursor in task id order, and the scan of the ledger and todo
  looks up the tombstone row by row, so the reading of one step does not grow with the size of the family. A job that has nothing left in normal steps and is only waiting for exclusive reclamation
  (`jobs_waiting_exclusive`) consumes no transaction and does not block the jobs behind it. `reclaim_mark_files` records the result of file deletion as
  `db_done → files_pending → done | files_failed`.
- **What is kept.** Usage (`usage_requests` / `usage_daily` / `usage_run_threads`), the learning-related tables
  (claims, improvement, memory), the request history of the index, `sessions` and aggregates, and `eval_samples`.
  Events that cannot be attributed to a run (Ownership (rows saved by old builds), Diagnostic, routing, and so on) also remain. The treatment of all tables is
  listed in `repo/thread_retention/catalog.rs`, and a test checks it against the schema.
- **Accounting.** Reclamation updates the daily and per-session aggregates of events, `sessions.total_event_bytes`, and the index's
  `charged_bytes` in the same transaction. For the index rows of a tombstoned run, because of the fence, the charge is not reduced until
  the last block is deleted, and at the end it is set to 0 as `deleted`.

## Expiry deletion of threads (runtime: startup phase, binding, reclamation)

> **How to read this after PR 20 (#866, ADR 0045 §20).** The inter-process owner mechanism of ADR 0024 (`OwnerHost`, `owners.db`,
> heartbeat, claim, Take over, `readonly_threads`) was removed. Descriptions below that touch on "owner" or "OwnerHost" are kept
> as a record of the specification before removal, and are annotated individually. The term "ownership root" remains, but
> it now means the shared root directory that holds the scratch and lock files (`.ownership-lock`, `.ownership-writer-lock`) and the binding files,
> and it does not include an owner registry. The 3-way merge of the sidebar (`merge_keyed` of `workspace-state`) and
> `shared_sidebar_transact` were also removed (the save lock and `read_unlocked` remain).
> The legacy embedded startup path (`--legacy-embedded`) was removed in PR A (#854) (the GUI no longer accepts `--legacy-embedded`).

`crates/runtime/src/thread_retention/` connects the storage foundation above to "when to confirm and who reclaims".
New confirmations are driven by the core's background tick, and do not depend on GUI connections or restarts. The setting is
`[storage.thread_retention] archived_delete_after_days` (default 7; 0 makes no new confirmations.
Even a legacy archive without a time does not skip the activity cutoff and the checks of plan C and the additional protections).

- **There are two maintenance locks.** The DB lease (`<db>.maintenance-lock`) and the ownership root lease
  (`<root>/.ownership-lock`). A running process holds both shared, and the startup phase holds both exclusive
  (acquired in the order DB → root; if the root of the maintenance lease cannot be taken, the DB is released too). The core's dedicated writer lease and the optional acquisition of the root are a separate contract (see the PR2a/PR2b section). Only a startup that got both can claim that no other evorch process
  exists. Because `ExclusiveLeases::downgrade` converts a flock non-atomically, it re-reads the tombstones and bindings
  **after** returning to shared. `Storage::open_with_lease` hands the DB lease to the writer thread.
  The executor of reclamation is only the one process holding `<db>.reclaim-lock` exclusively.
- **New confirmations come only from the online engine of the active core.** It re-checks the authority, binding, settings, closure, and plan C, and in the same IMMEDIATE writer transaction performs seal → tombstone/job → commit → publish to the common guard → release the seal (see the PR2b section for details). It does not perform candidate search for new ones at startup, owner classification, or the budget-doubling fallback.
- **The startup phase is for reclamation only.** `run_exclusive_phase` performs binding verification, bounded backfill, cleanup of the scratch of confirmed tombstones (cleanup of owner rows was removed in PR 20), oversized rows, the existing incremental vacuum, and artifact blob GC. It does not make new confirmations even in legacy embedded. Reclamation is delimited by counts, does not undo a deletion on a crash or failure, and resumes at the next startup.
- **Maintenance does not depend on the retention period or the binding.** The backfill and the reclamation of confirmed scratch, oversized rows, and vacuum work even with `archived_delete_after_days = 0`,
  and also reclaim oversized rows registered by other changes (`reclaim_oversized`). Oversized-row reclamation and vacuum touch only the DB, so they work
  even in a startup with a binding mismatch (`Skipped { BindingMismatch, maintenance }`). Scratch does not run.
- **Scratch is complete only when it has actually been removed.** `ThreadScratch::remove_thread(thread, max_entries)` removes the managed
  area synchronously, one entry at a time, without following links, and `complete` is true only when the dir itself could be removed.
  A tree that does not fit in the budget (`scratch_dirs` and `scratch_entries`) is left partially, appears in `ScratchReport.incomplete`, and
  the next startup continues. A failure such as permissions is `failed` (with the path) and is not counted in `removed`. Entries removed before the failure
  are also deducted from the budget (even on failure, later dirs never get removed beyond the budget). The existence check follows the same rule:
  only an explicit NotFound means "absent", and any other failure is reported as `failed`.
- **Scratch reclamation at archive time (while running).** Separately from deletion confirmation, after a family is archived, its scratch is
  released. The existing decision on whether archiving is allowed is not changed, and no new rejection or stopping of runs is added.
  Reclamation happens after the grace period of `[storage.thread_retention] archived_temp_file_delete_after_days` (default 1 day; `0` means no grace period) has passed,
  and the checker keeps an archive that is within the grace period (the hint is consumed). After the grace period, the existing sweep of archive cleanup
  sends the same hint again, and attachments are deleted by the same decision. The starting point is the archive time of the family; for an archive caused only by a close,
  it is the verified current close time (ns), and an old archive without a time is treated as past the grace period.
  The host's `SetFamilyArchived` (the archive of the old native GUI was removed in PR A) sends only the IDs of all threads of the family as hints to the archive service (`runtime::scratch::archive`) after the sidebar was saved successfully, after the save lock was released, and
  before the attachments are deleted (it is also sent for a repeated request with archived=true; it is not sent on a save failure, attachment Busy, or restore). The hints are only aggregated in memory, and
  reading the sidebar, re-verification under the current authority, and the rename are placed neither on the UI thread nor in a host command, but done by a dedicated archive thread (this used to be verified in an ownership write transaction; removed in PR 20).
  The success and the response of the archive do not depend on reclamation. A thread that is not in use is renamed and moved to `.trash-*`, and the physical deletion is done by an
  asynchronous collector. A thread in use is reclaimed after all its users have finished, and a completed turn waiting for input is regarded as idle.
  Waiting on a tool/question is not idle, and the run itself, child runs, and shell jobs are protected by individual identities. A shell job is released only after it is terminal and
  its teardown has been confirmed.
  On resume, the same path is prepared again and the disappearance notice is appended once. The checker that makes the decision is injected by the host with
  `workbench_host::scratch_archive::install`, and reads the shared sidebar with `read_unlocked`, without the save lock.
  A thread whose family cannot be resolved, a configuration without a shared sidebar, and a read error are kept without deletion, and the hint of a known unarchived thread is discarded.
  It does not touch the deletion API, locks, or root of attachments. **`.trash-*` is the source of truth on disk**, and is reclaimed at startup and on notification.
  The load is 2 ms per 256 entries, and Busy waits 100 ms once and retries. A failed tree is not retried in the same pass,
  there is no self-wake, and it is retried at the next notification or startup. On a normal shutdown, `stop_scratch_cleanup` is called after the producers are stopped and
  drained (the release of owners used to be here too, but it was removed in PR 20 (#866) together with the owner mechanism of ADR 0024.
  The reset at restart/takeover was likewise removed, and a normal Stop, shutdown, or planned restart does not delete thread scratch).
  Known limitations (the former "archived threads whose owner is another process may remain unreclaimed" went away with the removal of owners): pending hints exist only in memory,
  so they are lost in a planned handoff and are reclaimed at the next release or normal startup. The success of the archive and the completion of physical deletion are separate, and
  the latter lags. A tree that cannot be deleted remains with a diagnostic.
- **Progress.** `run_exclusive_phase_with_progress` notifies the start and end of the reclamation stages in order on the
  caller's thread (it also emits them at info to the `thread_retention` target of `tracing`).
- **owners.db is not used.** The owner registry was removed in PR 20, and neither the running plan-C decision nor the exclusive maintenance at startup reads owners.db, creates it anew, or cleans up owner rows.
  (Previously, the exclusive maintenance at startup cleaned up leftover owner rows only for tombstones that had already been committed.)
- **Binding.** The pair of the DB and the ownership root is recorded on both sides before the first automatic root cleanup (DB: `retention_identity` and
  `retention_binding`; root: `.evorch-retention-binding.json`. The root side is written durably first, then the DB side is confirmed by the writer and the match is verified. It is never overwritten).
  If either is missing, the `db_id` differs, or the sidebar (including a startup that passed a different file with `--state`) or the root differs, it is
  a mismatch, and no new confirmation or scratch deletion is done (removal of owner rows was removed in PR 20). Reclamation on the DB side, deletion of the artifacts' meta, and
  search exclusion continue. No rebind is provided. A state where the root's file points to the same DB and only the DB-side row is missing
  is resumed as the trace of a first attempt that stopped midway.
- **Reclamation (`ReclaimExecutor`).** The process holding the reclaim-lock performs, every 5 seconds, the remaining backfill, `reclaim_step`, and
  deletion of the artifacts' meta of `db_done` families (`ArtifactStore::remove_meta_for`). The scan of meta distinguishes
  results: all entries examined (`stop == None`), budget exhausted (`Budget`; continue from `last_name`), failure to obtain the listing
  (`Listing`; not completion), and individual read/delete failures (`failed`; not treated as absence). Only an
  explicit `NotFound` is allowed as absence. The files become `done` only when all entries have been examined with zero failures, and failures are retried as
  `files_failed` (given up and reported after 20 tries). Jobs are visited with a cursor of the family key, and
  even if some family has reached the retry limit, the families after it do not stop. One scan reads the listing of all entries once,
  but the names kept and files opened stay within the budget (default 5,000 per round), and one file is read only up to 1 MiB.
  A process without an artifacts store does not touch files. After removing the meta, the reference row of the same artifact
  (`artifact_refs`) is also removed (even if that fails, the files decision does not change; a remaining row is removed by the next startup's orphan-ref check).
  Blobs are not touched (only stage 7 of the startup phase removes them). During normal running it does not touch owners.db or
  scratch. Stopping is done with `shutdown()`, joining before storage is closed.
- **Guard.** Startup tombstones and online commits are reflected in the same updatable guard, and entry points that receive a deleted thread or run are rejected with
  `ThreadDeleted`: (`OwnerHost::start / claim / attach` were removed in PR 20) `bind_thread_root`,
  `create_thread_goal` / `restore_thread_goal` / `restore_thread_todo`,
  `set_thread_read_only_directories`, restoring and continuing a run (`resume_chat` / `wake_chat` / `continue_goal`),
  `delegate_chat(_seeded)`, the fork seed, the escalation seed, delivery of host input, compaction of a saved root, and
  answering a question. The list of public entry points, internal wakes, cached admissions, and reactivations, and how each is rejected (or why it is not needed), is
  fixed by the table in `thread_retention/tests/entries.rs`, and a test fails when a new entry point is added.
- **A startup that uses a different sidebar with `--state` becomes a binding mismatch, and automatic confirmation is disabled.**

## Reclaiming artifact files (stage 7 of the startup phase)

Archive deletion removes only `artifacts/meta/artifact-<id>.json`; the actual
`artifacts/blobs/<sha256>.<ext>` is content-addressed, so the meta of multiple threads may share it. Stage 7 removes, by mark & sweep, blobs
that no meta points to any longer. The source of truth for references is the DB's `artifact_refs` (one row per artifact).

- **Order of capture.** Write the blob → record the reference row in the DB and wait for the commit → publish the meta. If the recording fails,
  the meta is not written and `Err` is returned (only the blob remains, and the next sweep reclaims it). If a meta is visible, its row always exists.
  This order is in effect for a store that records references (`runtime::artifacts::store_with_refs(root, handle)`), which the GUI uses.
  The meta of a store that does not record (tests, headless) is made up for by the next startup's mark.
- **Mark.** It looks at the meta names in order, and opens a meta that has neither a reference row nor a `gc_unknown_meta` record to make it a row (per startup, up to
  `gc_meta_files` (default 20,000) files and `gc_meta_bytes` (32 MiB); bytes of reads that failed midway are also counted).
  A known meta is looked up only in the DB index and not opened. The number of names looked at per startup is up to `gc_meta_lookups` (100,000) (and the names kept are also
  up to this number). A `meta/` larger than that is scanned **split across multiple startups** by saving the position (`gc_state.meta_cursor`) and the "fingerprint of the names up to that position"
  (`meta_count`, and the hex `meta_hash`, the sum of the SHA-256 of each name modulo 2^256). At each startup the whole `meta/` is enumerated again, and if the fingerprint of the names up to the position differs from the saved value (a host that does not record references may have added a meta before the position),
  the pass is redone from the start. Additions after the position are still to be seen, so they have no effect. The startup after a completed pass is a new pass, and
  a meta added without a record is always found before the sweep. The cause of a redo is an addition or deletion before the position, so
  the fingerprint is a change detector (a miss is about 2^-256 per change unless names are crafted), and is not a proof of identity
  against someone who can write arbitrary names into `meta/` (that someone can also write arbitrary meta).
  In a huge store beyond `lookups`, if metas are added or removed on every startup in the middle of a pass, it never completes (this does not happen in a store within the budget).
- **Conditions for references to be complete (`refs_complete`).** **Only** when the pass goes past the last name (does not stop on the budget, and the fingerprint up to the position matches),
  all metas without references could be read and made rows, and there are 0 metas left in `gc_unknown_meta`.
  A meta whose enumeration fails, that cannot be opened, whose read failed midway, that exceeds 1 MiB, that is broken as JSON, whose `artifact_id` differs from the name,
  whose `sha256` is not 64 lowercase hex digits, or that is a directory or a dangling link cannot tell which blob it protects,
  so it is recorded in `gc_unknown_meta`, and **the sweep of all blobs is stopped until it is repaired or removed**.
  The same applies when `meta/` itself is missing or unreadable. A DB error is also not read as "no references", and the stage is aborted
  (`GcStop::Database`). Only an explicit NotFound (with the entry itself being absent) means "absent".
- **Orphaned reference rows.** Rows without a meta are checked from `ref_cursor` in batches of `gc_ref_checks` (20,000) and removed.
  This is done only when `meta/` could be enumerated, and rows that cannot be judged (failures other than NotFound) are kept.
- **Sweep.** Only when `refs_complete`. It examines `blobs/` in name order from `blob_cursor` onward, up to `gc_blob_entries`
  (50,000) entries, and unlinks a blob if no row has its sha256 (up to `gc_unlinks` = 5,000).
  The targets are only regular files of the form `<64 lowercase hex digits>.<alphanumeric extension>` (`.partial-*.tmp`, directories, symlinks, and
  other names are not touched). A shared blob remains until its last reference is gone. It runs only inside the startup phase (with both EX held), so
  it does not race with capture.
- **Resumption.** Every sub-stage is delimited by counts, and even if it stops midway (including a crash), the next startup can redo the same procedure
  (unlink is idempotent, and NotFound is treated as success). The report is `StartupOutcome::Ran.gc` (`GcReport`: the number of rows added,
  the number of remaining unknowns and the first few errors, the unlink count and freed bytes, `failed`, and `stops`). It is a completion item separate from DB deletion, and
  while `refs_complete = false` blobs merely remain and nothing else is broken.
- **Operation.** While a meta remains in `gc_unknown_meta`, blobs are not reclaimed. Repair or delete the files in the report's `unknown_sample`,
  and it resolves at the next startup.

## Expiry deletion of threads (GUI: startup, display, numbering)

The normal GUI connects to the core, and the core makes new deletion confirmations. The following are the display and sidebar rules shared with the startup reclamation of legacy embedded. The startup reclamation of legacy makes no new confirmations.

- **The three stages of startup.** ① `prepare()` (fixes the arguments, settings, and the paths of the DB, ownership root, and sidebar; holds no locks)
  → open the window. ② A background thread (`gui::startup`) takes the exclusive locks of the DB and root (`try_exclusive`),
  reads the sidebar, runs the startup phase, `downgrade`s to shared locks, and re-reads the tombstones and bindings.
  Progress is shown on the splash (`gui::app::splash`) stage by stage (● running / ✓ done, the number of confirmed families, elapsed time).
  Closing the window is ignored until the phase finishes. If another process holds the locks (`NoExclusive`),
  the phase is skipped and a normal startup follows, and `--demo` does not run the phase. ③ Within one frame, `build_workbench`
  (`Storage::open_with_lease` → the artifact store that records references (`store_with_refs`) → (`OwnerHost::open` was removed in PR 20) → the tombstone guard → the reclamation executor → restoring the history).
  Stage 7 (reclamation of artifact files) also appears on the splash as a stage.
  Failures in ② and ③ appear on the splash and stderr, and closing the window ends with code 1.
- **Numbering of the sidebar (the family holds the state).** Archive and pin are **per family**, and the thread record holds no state.
  A family = everyone descending from the topmost ancestor reached by following `parent_thread_id` (forks, old versions of rewinds, escalation children, and their descendants).
  The key = the ID of the topmost ancestor, which does not depend on the displayed version or the selected thread. The `families` of sidebar.json
  (`FamilyState { key, archived, archived_at, archive_revision, pinned, pin_revision }`) hold **one archive series and one pin series**
  (a family without state is unarchived, unpinned, with revision 0). The `archived` / `archived_at` / `pinned` of a thread record are
  **derived values that `SidebarState::refresh_derived` (the only writer) derives from the family and that are used for display, and are not saved**.
  The GUI, the mirror to the DB, the maintenance input at startup, and the schedule every 60 seconds all read `SidebarState::resolve_states` (the same resolution function).
  - **The only operations that assign numbers are archive / unarchive / pin / unpin.** Inside the save lock, it assigns a number to only the relevant series of the family against the latest sidebar (file + local
    3-way merge) and writes it (before the removal this was `shared_sidebar_transact`; removed in PR A), and immediately mirrors it to the DB.
    Archive and pin are **mutually exclusive**: archiving a family removes its pin (advancing the pin series by 1), and pinning an archived family
    unarchives it first (advancing the archive series by 1). A state with both (an old file or a merge) is always resolved by `refresh_derived`, keeping the pin and moving it toward
    unarchive. The pin of the lead's family is not projected onto a thread that received an archive by a lane's close (a superposition per thread)
    (the projected revision of the pin = the family's pin series + that thread's own archive series, which always advances at each open and close).
    When a pinned family has a lane that has not been closed, the host rejects archiving the family.
    A pin applies to the whole family (including past versions, forks, and escalations).
    If the lock cannot be taken, the local state is not changed and an error is shown. Even for a no-op operation, content saved by others is taken in.
  - **Adding children and switching versions only add membership.** Creating a child of a fork, rewind, or escalation, and switching versions, neither copy nor number the state
    (children read the family's state as it is). Fork, rewind, and version switching are done inside the save lock to prevent duplicate IDs, and
    if the lock cannot be taken or the file cannot be read, nothing is created. An escalation child is created while folding events, so it is not made to fail; it is added locally and
    merged at the next save (it holds no state, so the state does not diverge even while the lock cannot be taken).
  - **Merge.** (Historical note: the 3-way merge of two sidebars was removed in PR 20. What follows are the rules from before the removal.) `families` is the union of keys, and for each series the side with the higher revision is taken (if the contents differ at the same value, the protective side =
    archived / pinned; if there are two archive times, the later one; the result is the same whichever is local). A state present on only one side is kept. A saved revision does not go back through re-adding by a stale screen, replay, import, or restart.
  - **Projection to the DB.** The DB's per-thread columns are a projection (derived) from the family state. When a family's state changes, the
    upserts of all members are rebuilt and sent (new members get the same state too). Resending is idempotent, and even if the process dies, the next startup rebuilds it from the sidebar.
    **The source of the projection is only the "confirmed snapshot"**: the result of the last successful save or import by this process (the loaded file at startup),
    and it does not include unsaved children or merge results before they are taken in (an escalation child made while the lock cannot be taken does not appear in the DB until a save succeeds.
    If the merge at save brought in another's newer family state, the first row is created with that state and is not made a search target).
    Only a configuration without a shared file (tests) projects from the local state. The display of deletion holds (schedule) also uses the same snapshot.
  - **Membership that cannot be resolved.** A thread is "unresolvable" if its parent is not in the sidebar, the chain of parents forms a cycle, or two sidebars that gave different parents to the same ID were merged (it is left in `parent_conflicts`, and its descendants are held too). Such a thread holds no state
    (it is displayed as unarchived and unpinned), archive / pin operations are rejected, archive / pin are not sent to the DB (the DB's existing values are kept), and
    it is sent as unarchived in the deletion input, so the deletion of that family is held. The hover in the archive list
    shows the reason for the hold as "the family of related thread X cannot be resolved".
  - **One-time conversion (sidebar version 1 → 2).** In the exclusive phase of startup, it is performed when the old format (archived / pinned per thread) is
    read, and it is saved before being used for decisions. A family is archived only when all family members are archived
    (`archived_at` = the maximum of the members that have one; if no member has a time, it stays without a time = a target immediately).
    **A mixed family (only some archived) is made unarchived, and no new time is created.** A pin is pinned if even one member is pinned.
    The revision starts at 1 higher than the maximum of the old members and the DB-side value (the revision of the thread rows), so it is not ignored by the DB.
    The numbers of converted families, mixed ones, and unresolvable ones appear on the splash. It is not converted afterward.
    **Only the side that holds exclusivity** does the conversion, the matching with the DB's revision, and the saving. When a startup that cannot take exclusivity (another process holds the DB)
    finds an old-format sidebar, it neither publishes nor saves the converted state, and fails the startup (close the other windows and restart).
    A `NoExclusive` startup with the new format (version 2) is as before. Even if an old-format file is read after startup (a write by an old program), it is not converted, and
    is merged as a file that holds no family state.
  - When sidebar.json cannot be read (it is broken), archive / pin operations and normal saves fail with an error without overwriting the file
    (writing a stale state without being able to confirm the pins / archives of other windows would be used for later deletion decisions).
    Even when an import fails, a normal save re-reads the same file and merges, and does not overwrite while it cannot be read.
- **Project layout (`project_layout`).** The order and categories of the sidebar's projects are one optional field of `sidebar.json`
  (`{uncategorized: [project id], categories: [{id, name, projects: [project id]}]}`; category ids are random `cat-xxxxxxxx`, never reused). It only names projects:
  it registers nothing and changes neither trust nor directories. It covers the projects `list_projects` lists, which includes the launch project of the core that the sidebar does not register.
  - **Nothing saved**: the projects are listed by name, all uncategorized. The first write (a manual edit, or a project registration) fixes that order, and a project registered later goes to the end.
  - **A layout that cannot be read** (unknown field, wrong type, empty, over-long or duplicate category id, empty category name, a project listed twice) does not affect the rest of the file.
    The core lists the projects by name, reports the reason in `get_project_layout` (`unreadable`), and keeps the stored value as it is through every other write.
    Only an explicit rearrangement (`set_project_layout`) replaces it.
  - **Over the limits** (more than 2048 projects or 128 categories): `get_project_layout` answers `limit_exceeded`; the saved data is not cut or rewritten, and the other queries are not affected.
    Reduce the projects or categories by hand in `sidebar.json` while the core is stopped.
  - A write is checked against the layout's revision; a stale revision gets `conflict` and nothing is written.
- **Cleanup after confirmation.** Threads that appear in the re-read tombstones are removed from the sidebar, `user_messages`, drafts, and the selection, and
  do not come back through the sidebar's 3-way merge, import, restore, or just before a save (even a save that does not merge) (the tombstone takes precedence over the merge rule
  of "keeping the other side's edits"). (The 3-way merge itself was removed in PR 20.)
- **Guard.** In the core, the runtime, the host, and the planned path share the same updatable guard (previously this also included OwnerHost, and legacy embedded set the same tombstone snapshot taken at startup on both the runtime and OwnerHost. Both are removed).
  The setting on the runtime is done before using the runtime's entry points such as restoring goals and procedures, and the restore functions take the evidence of the setting as an argument.
- **Display.** On the hover of a title in the archive list, it shows "Deletes in N days" / "Waiting for online cleanup" /
  "Deletion on hold (reason)" (previously, while an owner held it, "owner active until <local date and time>" was also shown, but it went away with the removal of owners) (nothing is shown if the feature is disabled. There is no "delete now"). The state is computed by a background thread
  after startup, every 60 seconds, and after archive / unarchive / pin, and includes the hold reasons (pin, owner,
  related threads not yet due, unresolved lineage, still exploring) of explored families. When the binding is mismatched, it shows "Deletion disabled (configuration mismatch)".
  The GUI wording is in English, to match the existing GUI.
- **Notification.** Only when there was a confirmation (or a failure) after startup, one "Startup maintenance: deleted N threads
  (M runs); about X MB will be reclaimed. Skipped: …" is shown (when artifact files were removed,
  "removed N unused artifact files (X MB)."; when reclamation is stopped by unreadable artifact records, the count is in Skipped). A binding mismatch shows "Thread deletion is disabled
  (configuration mismatch: reason)". `NoExclusive` is not notified, only logged.

## Known constraints

- Shrinking presumes a stopped DB. `compact-events` rejects a running store even for a preview, and only `backfill-events` can be used while running. There is no way to bypass the lease (`.maintenance-lock`).
- There is no option to disable the backup, and the free space guide is 4 times the DB size (`required_free_space_bytes`). The compression estimate is a sample estimate from at most 1,000 values, and the final size is not guaranteed.
- An existing single row over 64 KiB is not split and is reported in `oversized_rows`. When the sidebar cannot be read, delta aggregation is disabled (the other stages continue).
- For a history where wall_clock is non-monotonic and only events that are to be deleted cross the time decision for user-input insertion, preserving the display order is out of scope.
- `--delta-mode delete` loses the reasoning display and incomplete bodies. It can be undone only from a backup.
- A long-running reader causes the WAL to grow during backfill.
- Live retention during continuous operation limits the deletion amount and time per tick, so an existing large backlog is processed in bulk with this procedure.

## TaskProgressed maintenance

The procedures and contracts for `evorch maintenance strip-task-progress-cursor`, which removes the obsolete cursor of `Orchestrator/TaskProgressed` events offline, and for live retention, which deletes redundant progress events while running.


Installing or updating evorch does not run this offline repair. **Do not
run either preview or `--apply` until all evorch GUI/runtime processes have exited.** Use a version
containing this command; do not run older binaries against a store while it is
under maintenance.

### Offline: strip the obsolete cursor, not task history

```sh
# Read-only preview; this is the default, without --apply.
evorch maintenance strip-task-progress-cursor \
  --db "$HOME/.config/evorch/evorch-events.db"

# Stop all evorch processes first. Choose a new, private backup filename.
evorch maintenance strip-task-progress-cursor \
  --db "$HOME/.config/evorch/evorch-events.db" \
  --apply --backup /private/backup/evorch-before-cursor-cleanup.db
```

The preview reports target rows, UTF-8 payload bytes, serialized cursor-value
bytes (including JSON quoting), and estimated payload reduction. It does not
print task text or cursor content. Estimates are not a promise of physical
file-size reduction: indexes, free pages and SQLite packing also matter.

Apply creates a consistent `VACUUM INTO` backup **before rewriting any event**,
checks it, then removes only
`$.payload.payload.progress.resume_cursor` from `Orchestrator/TaskProgressed`.
IDs, envelopes and all other JSON fields remain unchanged. JSON whitespace is
normalized by SQLite's `json_remove`. Ingress SecretGuard/redaction are not
bypassed to insert new content: this operation only removes a field from
already-persisted data. Quota aggregates and the session byte projection are
adjusted in the same transaction.

- Backup defaults to `<db>.before-task-progress-<timestamp>.db`; it never
  overwrites an existing file. Backups contain the old cursor data. Keep them
  private and delete them later under your own retention policy.
- `--no-backup` is an explicit opt-out. `--backup` and `--no-backup` conflict.
- `--batch-size 32` is the default, bounded to **1–256 rows**. Each batch commits.
  Interruption leaves completed batches valid; running again finds only rows
  which still contain the cursor. A failed backup leaves the source payloads
  unchanged; a failed rewrite/vacuum may leave committed progress. Keep the
  original backup and rerun with a different backup path (or explicitly
  `--no-backup`). Never replace the live file with a backup while evorch runs.
- Full `VACUUM` is on by default; `--no-vacuum` skips it. It can take minutes or
  longer, depending on DB size and disk throughput, and is not cancellable via
  an application progress UI. Plan downtime. Output includes before/after
  database sizes and whether vacuum/WAL truncation completed.
- Free-space checks are conservative: allow up to **4× the original database
  size** for backup plus source scratch/WAL. Space checks cannot reserve bytes;
  other processes may consume space afterward. Unix free-space checking is
  supported; other platforms refuse apply rather than guessing.
- Finish with `wal_checkpoint(TRUNCATE)`. A failure is an error, not success.

#### In-use detection and limits

New storage writers hold a shared `<canonical-db>.maintenance-lock` lease for
their entire lifetime; maintenance obtains it exclusively without waiting.
An idle new writer is therefore detected. Do not delete this lock file: its
stable inode is part of the protocol. Multiple normal writers remain supported.

Apply also uses `busy_timeout=0`, `locking_mode=EXCLUSIVE` and `BEGIN EXCLUSIVE`,
and keeps the connection/exclusive mode until backup, every batch, vacuum and
checkpoint finish. **Plain `BEGIN EXCLUSIVE` alone is not exclusive of readers
in WAL mode.** Active legacy/non-cooperating SQLite readers/writers cause refusal
rather than being waited out. An older process which has not opened/touched the
DB yet cannot be inferred from SQLite locks. An idle legacy connection without
a held SQLite lock also cannot always be distinguished from a closed process.
This is why stopping *all* processes remains an operator prerequisite. Symlink
aliases resolve to the same lease; hard-link aliases and network filesystems
with unreliable locking are not supported safety guarantees.

Both previews require the existing maintenance lease and a checkpointed,
offline store. They never create even a missing lease: if it is absent, start
current evorch once and exit cleanly first. Canonical paths are used to inspect
the real DB/WAL/SHM, including through symlinks; metadata errors are errors.
A nonempty WAL (for example after a crash) is refused **before SQLite opens
the source**, rather than allowing a read-only SQLite connection to initialize
or create SHM. Start evorch once and exit cleanly to checkpoint it, or use
explicit `--apply` while offline (with the normal backup safeguards).

Only after confirming WAL is absent or zero bytes do previews use immutable
read-only SQLite to avoid all source/sidecar writes. DB/WAL/SHM presence, size
and mtime are checked before and after reading; any change rejects the result.
This is an offline contract, not a supported live snapshot: a legacy process
that ignores the lease can race these checks, and same-size/mtime-preserving
external modifications cannot be detected. Stop all processes, including older
versions, before either preview. No writable-SHM or private-copy fallback is
used.

### Live: replay-equivalent retention

Maintenance inspects at most **one candidate index entry / task per tick**,
using an ID-leading partial index and a fixed upper event-ID cursor for the
pass. Excluded/malformed entries advance the cursor too. A task can be revisited
by later entries; every visit remains bounded. New arrivals beyond the upper
cursor are excluded by the index range, not scanned and filtered afterward;
eligibility and deletion share an immediate writer transaction. Other writers
cannot append between the check and deletion. Normal bounded incremental vacuum
and WAL reclamation follow, yielding to the writer command loop between ticks.

Candidate tasks must be `Completed` or `Cancelled` in the **bounded replay**
of the task's events, without relying on a pre-existing `tasks` table row,
and their latest progress must also be terminal. No progress of any run
generation may follow an earlier terminal fence. `Stopped`, `Failed` and other
states are excluded. Failed is not a terminal fence in the production projection
and can be followed by retry progress; treating it like Completed is unsafe.

For each candidate, retain:

1. The first TaskProgressed with non-null input, if one exists.
2. The latest TaskProgressed (one row if these are the same).

**Delete nothing unless both replays are exactly equal:**

- Full production tasks projection, compared as the complete TaskRecord
  (including input, progress JSON, status, attempts, artifact, failure reason,
  heartbeat, timestamps and attribution).
- Full durable task GUI model, including title, run association, state,
  max-attempt count, last nonempty artifact and detail/failure text. The GUI
  reexports the same implementation that this safety check runs.

TaskCheckpoint and task-related Lifecycle events participate in both replays
but are never deleted. No other event variant is deleted. Run generations are
not combined or reset by a SQL shortcut: both original generation fences run
in replay. If the retained pair would choose a different generation or lose
any state, that task is excluded. In particular, the intermediate-artifact
regression (`input → artifact → terminal-without-artifact`) is excluded.

To bound memory and writer latency, tasks exceeding **256 progress/checkpoint
rows or 16 MiB**, or independently 256 lifecycle rows/16 MiB, are excluded.
Unknown/undecodable records also fail closed. Exclusion favors unchanged
behavior over maximal disk recovery. The rule does not promise every task can
be reduced, nor exact preservation of the deleted historical timeline itself.

Disable live retention in configuration (or use the equivalent environment
layer `EVORCH_DIAGNOSTICS__RETAIN_TERMINAL_TASK_PROGRESS=false`):

```toml
[diagnostics]
retain_terminal_task_progress = false
```

Analyze a checkpointed offline store without applying retention, migrations or
vacuum (the same offline lease/WAL checks above apply):

```sh
evorch maintenance preview-task-progress-retention \
  --db "$HOME/.config/evorch/evorch-events.db"
```

The result reports examined/eligible/excluded task counts and deletion bytes.
The store may grow after it is restarted, so the preview is not a reservation or
exact prediction of a later maintenance pass.

An earlier implementation's all-excluded result was caused by its dependency
on the stored `tasks` projection, which ordinary event append does not update;
it was **not** evidence that exact replay always differs. This rule now derives
terminal state from bounded event replay. Connecting the application's stored
projection to ordinary append is a separate, pre-existing issue and is not
changed here.

The two operations have different roles: retention removes redundant whole
progress events only when replay is unchanged. It deliberately keeps first
input/latest rows, which may still contain old cursors, and excludes oversized
or non-equivalent histories. The offline command removes obsolete cursor
fields from **all** matching progress rows, including those retention keeps or
cannot safely delete. Only the offline full vacuum promises an attempt at
repacking the whole database.

#### Read-only observation during development

On 2026-10-26, the then-current live store (schema v24; no v26 index was created)
reported 588 examined tasks, **588 excluded**, 0 eligible and **0 bytes** of live
retention savings under the strict comparison. This is not a promise that the
old history can be compacted: safety takes priority over recovery.

The separate read-only cursor preview reported 9,260 target rows,
893,633,858 payload bytes, 860,780,044 serialized cursor-value bytes and
860,937,464 estimated payload reduction bytes. These counts differ from the
older investigation because the store continued growing. No apply, vacuum or
checkpoint was performed on that store.


## Clearing what blocks archiving (`cleanup-archive-blockers`)

Automatic archive holds threads that have unanswered questions or managed lanes (attached / summary) that have not been closed.
This is an offline-only command to clean up the existing backlog **exactly once**. It adds no new online API or writer command.

- A question goes to a new terminal state, **cancelled**. No answer, answer source, approval, or review evidence is created, and it is not answered either (it appears in `user_answers` / `subagent_questions` with `cancelled: true`). In the same transaction, the pending lane Question notification of that question is made obsolete (the lead is not woken).
- A lane becomes **discarded** through the existing close transition (the closer is `maintenance_cli`). The run's stop, workspace, and report state are not changed. If the lane is re-opened later, it returns to being treated as open as usual, and is not closed again by the old plan.
- Detached lanes and lanes that already have a valid close are out of scope.
- Cancelling and closing do not lift other protections (pin, goal, recent activity, and so on). A thread whose protection is lifted is automatically archived, and by default it may be **automatically deleted 7 days later**.

### Procedure

1. Stop evorch (the GUI, the core, and the CLI) completely. Do not assume it has stopped merely because the GUI was closed.
2. Start a new evorch once and exit normally, so that the schema is latest and the WAL is empty (an old schema or a non-empty WAL is rejected by both preview and apply. This command performs neither migration nor WAL recovery. Do not delete the WAL or lock files by hand).
3. Save and read the JSON of the preview (read-only. It neither creates nor modifies the DB, WAL, SHM, lease, config, lock, or `sidebar.json`).

```sh
CONFIG="$HOME/.config/evorch"
umask 077
evorch maintenance cleanup-archive-blockers --config-dir "$CONFIG" > /safe/place/cleanup-preview.json
```

   What to check: the complete list of target questions and lanes, exclusions and their reasons, items that cannot be processed (`unprocessable`), `apply_allowed`, the number of lead recipients of the new Closed notifications, and the 3 hashes (`source_image_sha256`, `target_manifest_sha256`, `plan_hash`). A `--db` that points to a DB other than the one in `config-dir` requires the corresponding `--config-dir` (its core lock and `sidebar.json`).
4. **The preview is not permission to apply.** After reviewing the content and agreeing, apply with the same plan and a new backup destination.

```sh
evorch maintenance cleanup-archive-blockers --config-dir "$CONFIG" --apply \
  --plan /safe/place/cleanup-preview.json --backup /safe/place/evorch-before-cleanup.db
```

If no file exists yet at the path given to `--backup`, a new verified backup is created. If one exists, it is reused only when it matches the same plan's image byte for byte, and is never overwritten. The backup contains the original data, so be careful in storing it (it is the main DB only and does not include the sidebar or artifacts).

### Exclusion and safety contract

- Apply holds the config's launch / lifetime lock, the DB's maintenance lease, and the SQLite exclusive connection until it ends. It is rejected if the core is running or starting. If there is no lock file, the preview treats it as "core not in use" and defers to the DB's lease, and rejects other anomalies.
- An apply that has not been applied needs all of "the WAL is empty", "the SHA-256 of the main DB matches the plan", and "the re-enumerated targets match the plan's manifest". **If the core was started even once between the preview and the apply, a new preview is required.**
- A question is excluded as a "remnant" only when its requester, root, and all inheriting runs have all been deleted, and there is no binding to a living thread in either the DB (`thread_runs`) or the sidebar's `run_ids` / `root_run_id`. Items that cannot be judged (an unreadable or unknown-format `sidebar.json`, a pending notification addressed to a deleted thread, and so on) are unprocessable, and even one of them makes the whole apply rejected.
- All changes are made in a single transaction after the backup is verified, and a completion receipt (only hashes and counts) is saved. At the end, `wal_checkpoint(TRUNCATE)` is performed.

### Re-run and interruption

- An interruption before commit rolls back everything. It can be re-run with the same plan (the verified backup is reused).
- Re-running a completed plan returns `already_applied` and changes nothing.
- If the checkpoint did not finish after commit, do a normal startup → normal exit → **re-run apply with the same plan** and confirm `already_applied`.
- Anything else (for example, the DB has changed without a receipt) is rejected without change. Start over from a new preview.

### Writer lease (PR2a)

In addition to the config's launch / lifetime lock and the DB maintenance lease, apply **acquires exclusively, in the order DB → root, the core's dedicated DB writer lease (`<db>.writer-lock`) and root writer lease (`<ownership root>/.ownership-writer-lock`)** and only then checks the WAL. It does not wait, and if any of the core, a legacy embedded writer, or a core of another DB sharing the same ownership root is running, it is rejected without change. The ownership root is the same `$XDG_STATE_HOME/evorch/threads` as the core's (`~/.local/state/evorch/threads` if unset). If the directory does not exist, it is created and the root lease is actually acquired and held until apply ends (if it can be neither created nor acquired, it is rejected). The preview takes no lease and creates no lock file.

## Thread auto-archive and online deletion (PR2a/PR2b)

```toml
[storage.thread_retention]
auto_archive_after_days = 7
closed_lane_archive_after_days = 1  # grace period after an explicit lane close; 0 means a close never archives
archived_delete_after_days = 7
archived_temp_file_delete_after_days = 1  # 0 means no grace period (it does not disable deletion)
```

- Each, independently, disables new archive / deletion confirmations with 0. `closed_lane_archive_after_days` is the grace period from an explicit lane close until the lane and its sidebar descendants are archived (the lane's PR monitoring stops and its reminders are held at the close itself). The core's retention coordinator decides at most one due lane per tick, oldest close first, only when it holds the writer authority, and the existing persistent pending close projection then applies the archive; `0` stops these decisions. Explicit values such as 30 are kept. Reclamation of confirmed deletions and the attachment cleanup of confirmed archives continue if the necessary authority is present.
- `archived_temp_file_delete_after_days` is the grace period from an archive (manual, automatic, or a lane close, counted from the archive decision) until the scratch and attachments are deleted, and only `0`, unlike the other keys, means "no grace period". It does not delay the archive itself. Reclamation after a tombstone and explicit disposal do not wait for the grace period.
- **The default for deletion when omitted is 7 days. Existing archives from 7 to 30 days ago may also become deletion targets in the online maintenance of a live core.** To keep 30 days, specify it explicitly. Before the core's readiness, no bulk search or confirmation of new candidates is done. An old archive without a time is also decided without skipping recent activity and protections.
- **In a normal single core, automatic archive, attachment cleanup, and scratch hints work even without client connections.** The dedicated DB writer lease (`.writer-lock`) is mandatory-exclusive. On contention, it uses a wait budget of at most 100 ms outside the async executor (10 ms × 10 times, waiting for a short-lived writer to release), and if it is not released, startup is rejected with a reason. Acquiring the maintenance lease also uses the remaining budget, so that the core's whole lease wait fits in the same 100 ms budget (the time taken by the existing exclusive processing at startup itself is separate). Normal foreground handlers do not enter this wait. Overruns due to OS scheduling are possible.
- The root writer lease (`.ownership-writer-lock`) is tried only once after the DB's. When a core of another config-dir / another DB uses the same ownership root, the later one also starts, but automatic archive, online deletion confirmation, and automatic cleanup under the root are disabled as `AuthorityUnavailable`. Existing DB reclamation that does not touch the root continues. It is not promoted even after the first one exits, and stays disabled until restart. A held tick does not open the DB, sidebar, or attachments, and takes neither the host mutex nor the sidebar / attachment lock. The reason is written to the startup log.
- The writer lease and the existing maintenance lease are different things. The core and a read-only inspect share maintenance, and offline maintenance stays exclusive. Lock files are not unlinked. A direct `Storage::open` and the old `--legacy-embedded` acquire the DB writer lease shared, so while the core is running they are rejected with connection guidance. Simultaneous use with old binaries that do not honor the new lease is not guaranteed.
- The final decision on close-derived scratch and attachment reclamation relies on the core's writer fence. Direct SQLite writes that do not honor the writer lease are likewise outside the guarantee, as above.
- Automatic attachment cleanup / scratch hints require the authority of both writer leases and a matching DB/root/sidebar binding. For Unbound, the root side is written durably outside the host lock, the DB side is confirmed by the writer ACK, and cleanup happens after re-verification. Even on Mismatch the archive itself is saved, but no automatic operation under the root is done. Symlinks are not followed and nothing outside the root is deleted.
- The planned successor also acquires with DB mandatory / root attempt, and does not start the retention producers before adopt / activation. At stop, the order is stop new ticks → worker join → storage barrier / exit, and the lease covers the lifetime of the writer and producers (previously this also included OwnerHost, but it has been removed). Maintenance does not add to the core's idle busy reasons, and does not process after the core exits.
- Archive uses the conventional sidebar family, and deletion is all-or-nothing over the existing closure (parent-child, run binding, usage, lane management, unretired recovery manifests, and so on). The online deletion described later reuses the same plan C as archive.
- **The decision keeps no derived state.** One tick decides only one family, within the same section of the host mutex's `try_lock` and the sidebar lock, directly from the source of truth (events, the acceptance table, `run_contexts`, questions, evaluation samples, lanes, `lane_handoffs`). What is kept across ticks is only the sweep position (for the tool-body unit, the continuation position and failure count above, plus the volatile exclusion set of the idle side), and there is no intermediate decision result, projection, backfill, or trigger. v75 adds only 4 indexes (no tables or triggers).
- The decision procedure is, in order: re-reading the sidebar, taking admission gate stamps (overall, thread, run), in-memory checks (running runs, in-memory goals), a DB decision in one read transaction started after the stamps were taken, checking that the stamps match, then saving, mirroring, and notification. If a foreground admission or event publish comes in between taking the stamps and the re-check, it does not publish. An admission after the re-check is handled as a normal operation on an archived family.
- Activity is seen through the `run_id` header of events and the `accepted_at_ns` of the acceptance tables (`host_input_receipts`, `host_chat_submissions`). The kinds are MessageCompleted / FinalResultPublished / MessagePart, TurnCompleted, Delivered (resends are counted too), and the AgentRunStateChanged that shows entering or leaving Running (only this row is decoded). Viewing, sidebar operations, goal / lane / usage, history rebuilding, handoff copies (which keep the original time), republishing at restore, question cancellation, and lane close are not activity. The family's deadline is 24 hours × the number of days from the maximum of the last activity of all members (reached at or after the boundary time, and no early processing on overflow).
- An empty thread (no runs and no messages) becomes a target by the number of days from its creation time. For a run that has no events and no acceptance rows and only a conversation (`run_contexts.message_count > 0`), its saved time is used as an upper bound in the direction of delay. A run without even a conversation is not delayed.
- Pins, running / waiting-to-start, restore / wake / compaction in progress, incomplete goals (other than Complete), evaluation samples, unanswered questions (including children and inheriting targets), open attached/summary lanes, and an unapplied membership projection protect the whole family. A normal wait between turns is not confused with running. While `backfill_pending` (the backfill of the events header is incomplete), all families are held.
- For a goal, the latest snapshot per run is read one at a time through the partial index `idx_events_goal_by_run`, and the thread's latest is taken as the current goal. If `lane_handoffs` has a receipt of the same goal_id at or after committed (originating from the source run), the goal has been handed off and does not protect the source (it does not depend on completion or replacement at the destination). An uncommitted receipt protects.
- The budget of one tick is: R=1,024 threads + runs of a family, P=16 tail rows per run, Q=512 tail rows per tick, K=128 goal decodes, and 2,097,152 bytes read. Each statement that explores events fixes its index with `INDEXED BY` (the exception is statements that read, by primary key (id / rowid), the body and shape of one selected row). Exceeding it, a decode failure, or a snapshot naming a thread outside the family is held (`FamilyRunBudget` / `ActivityProbeBudget` / `GoalDecodeBudget` / `GoalUndecodable` / `GoalOutsideFamily`).
- Automatic processing runs only when a dedicated thread can `try_lock` the host mutex. Foreground handlers, the Busy contract, and the attachment → sidebar lock and synchronous deletion of manual archive are maintained. The remaining admission window from the final re-check to the rename is tolerated. No new intent hold or arbitration is placed.
- One tick is at most 1 family decision, 1 publish, 1 `remove_thread` call (the existing 4096-entry bounded deletion), and 1 scratch hint member. The sidebar's archived state is the only durable intent for attachment cleanup, and the cursor is in memory. Until `archived_temp_file_delete_after_days` (default 1 day; `0` means no grace period) have passed since the archive, the attachment cleanup and scratch hint of that member are not done and only the cursor advances (`ArchiveGracePending`), and they are done at a later sweep after the grace period. The deadline is not recorded. A restore after the grace period completes the cleanup of remaining attachments first, as before, and a restore during the grace period leaves the attachments. Symlinks are not followed and nothing outside the root is deleted. A failure does not roll back the archive time.
- Scratch uses only the existing hints, the same as manual. Resending hints is tolerated, but because of constraints of in-process state and leases, old threads and the like may not be reclaimed. Issuing a hint does not mean the durable completion of scratch deletion.
- Expiry processing is not an idle busy reason. The core is not kept resident merely for maintenance (`idle_grace_secs` defaults to 60 seconds). While stopped, no separate daemon processes it, and it resumes at the next run. When preparing a planned exit, the auto-archive owner is paused / drained by the existing ProducerGate, and at stop new ticks are stopped and joined before the storage barrier. ReclaimWorker is unchanged.
- Diagnostics are structured logs of the `thread_retention` target and a bounded `RetentionReport`. Bodies are not recorded, and the auto-archive line does not re-emit the same reason every tick (the dedicated target for tool bodies is emitted every tick, as above). `AttachmentCleanupPending` is a category that combines incomplete and failed.

### Known limits

In the direction of delay (manual archive is possible):

- The source of a handoff without a receipt (before v54, the non-durable path for tests) remains under goal protection.
- A family exceeding R is not automatically archived.
- A family that has a run with more than P non-activity events within the recent number of days is delayed.
- A conversation duplicated by fork (no events) is delayed by the save at restore.
- If more than K goal `lane_handoffs` receipts have accumulated on one source run, it is held (`GoalDecodeBudget`).

In the direction of mistaken archiving (an accepted range):

- When the clock was set back by the archive days or more.
- Changes committed without passing the gate after the read transaction started (under the authority there is no writer from another process).
- A change of activity attribution made only by a payload that disagrees with the `run_id` header (the header is the source of truth).
- An out-of-band rewrite that reverses the header's `wall_clock_ns` against ID order within the same run (such as making only the time of an old ID newer). The decision stops after reading from the run's maximum ID toward the tail, so it misses recent activity. The production events write path (append, delta compression, payload rewrite, backfill) does not rewrite `wall_clock_ns`, and delta compression also keeps the first row's id and time, so none of them creates this reversal.

### Measurement

The set of decision SQL is measured with `cargo run --release -p storage --example retention_decision_measure -- <work-dir>` (only synthetic fixtures; real data is not used). The criteria and budgets are declared before measurement, and the results are recorded in the PR. For the sidebar's lock section, 1,000 threads must be at most 50 ms at p95 and at most 100 ms for the maximum over all observations, and 2,000 threads at most 100 ms for the maximum over all observations (a check that there is no abnormal blocking). The performance of PR2 is recorded and checked from the same viewpoint.

### Protection of online deletion and known limits (PR2b)

- While the core is alive, even with 0 clients, the sweeps of archive and deletion advance alternately. The deletion deadline is the latest of each member's archive time plus the configured days, and a closure that has activity within the same number of days is held. The displayed deadline is an approximation of the earliest deadline and not permission to delete.
- In the writer's IMMEDIATE transaction, it re-verifies the closure fixed point, the archive / deadline / pin of all members, plan C, the additional protections, and the binding. The incomplete goals, unanswered questions, and open lanes of plan C also protect the deletion of a manual archive. Evaluation samples, an unapplied membership projection, restart/recovery evidence, prepared claims, unretired manifests, and unresolved lineage/backfill also protect. Online confirmation does not use the old owner/claim classification of owners.db.
- Only a between-turns waiting run of a closure that has passed all deadlines and protections is made terminal through the existing stop path. If there is a turn in progress, unprocessed input, an unresolved admission, or compaction, it neither stops nor confirms. Input and stopping are ordered atomically by the same acceptance serializer. After confirming the persistence of the stop event and the termination of the actual task, it confirms again. The stop creates neither new activity nor a completion wake of the parent. If it can no longer be confirmed after stopping because of a pin or the like, it is not resumed automatically and is left to the existing restore path by the next user input. A terminal entry without evidence of task termination is also held.
- The final stamp comparison and the seal are done inside the same memory mutex. A queue wait is not sealed. A synchronous writer request and a bus publish wait until the seal of one commit is released, and are not turned into an internal failure or an event drop by Busy. After a successful commit, it publishes to the shared updatable tombstone guard and then releases. Rollback / error / panic release, and a commit failure is not published to the guard. A terminal entry after deletion cannot be executed and is not revived in the sidebar. A failure in the post-processing of the sidebar save / notification is repaired at the next tick with the tombstone as the source of truth.
- The online path has eight independent meters: 1,024 members (thread + run), 16,384 closure edges, 256 tasks, 4,096 side-effect rows, 4 MiB of side-effect bytes, 131,072 usage-ledger scan rows, and the screen's separate limits of 1,024 threads and 16,384 edges. These are work-accounting limits, not one shared pool; 32 MiB is a charged-work figure, not an in-memory ceiling. A closure over a limit is not partially deleted and is held with a reason. A seed held over a budget is evaluated again after 24 hours of tick time (the record is volatile, so it is also evaluated again after a core restart), through the normal closure, prepare, and confirm path with every protection. Each exceeded budget writes one saved `thread_retention::online` line "online retention budget exceeded" with the stage (`closure`, `prepare`, or `confirm`), reason, table, key, limit, use, and the rows counted per table and key; a decision budget logs all of its limits and what it read instead of a single limit. The `budget` field of the hold line marks a budget reason. There is no budget-doubling fallback at startup. The sweep ensures that holds, failures, and waiting for oversized rows do not stop the following candidates. v77 is only indexes for the online SQL, and creates no new persistent decision table, trigger, or cursor.
- The usage ledger (`usage_requests`) is no longer counted by the side-effect row budget. The online closure reads it through a budgeted resolver instead (the parent of a run, in both directions), with one budget, `OnlineBudget.ledger_scan_rows` (default 131,072 rows per `closure()` call, each run read at most once per call). One extra row is read to detect an over-budget scan, so a closure call can read at most 131,073 ledger rows; three calls can read up to 393,219. The identifier bytes it reads are charged to the existing `side_effect_bytes` budget. Two new hold reasons exist: `LedgerScanBudget` (the ledger rows read exceed `ledger_scan_rows`) is a budget reason, so it is re-evaluated after 24 hours and gets the budget diagnostic line above; `LedgerParentAmbiguous` (a run that resolves its parent through the ledger has more than one distinct non-NULL parent) is an ordinary hold, neither budget-classified nor re-evaluated after 24 hours. In the diagnostic line's per-table tally, `usage_requests/run_id` is the raw number of ledger rows read by the parent lookup, while `usage_requests/parent_run_id` is the number of executed seek statements (the final one that finds no child included), not a raw row count.
- **Early hold of a protected family.** Before the online closure walks a candidate, it follows the seed's lineage parent and managing lead (the closure's own `THREAD_STEPS[0]` and `[4]`) and holds with the existing `Pinned`, `MemberNotArchived` or `MemberNotDue` reason at the first thread the sidebar protects. This is not a budget reason, so it is neither deferred for 24 hours nor logged as "online retention budget exceeded". Anything the screen cannot judge (a tombstone, an unresolvable lineage, an oversized ID, a member or edge limit) falls through to the unchanged closure.
- **Limits.** The screen has its own counters, independent of the closure's. Against the default budget it reads at most 1,024 threads and 16,449 charged rows (edges 16,384 plus an indivisible 65-row lineage check), plus uncharged point lookups on tombstones. A fall-through evaluation therefore charges up to 32,898 edges, and the whole evaluation can charge up to 65,796. The probe can read 4,097 rows to detect a side-effect row-budget excess; including the 2,048 row-shape estimates, the upper bound is 6,145. The 1,025th member is inserted before the member limit is detected. Outside the usage ledger, reads can materialize up to 512 times the maximum ID length, so accepted IDs alone could account for about 4 GiB. The ID-length check applies after SQLite returns an ID; it does not bound all temporary memory to 4 MiB. Each evaluation also builds a map of the whole sidebar (O(n log n)), which VM-step measurements do not include.
- These limits bound counted work, not elapsed time. In P0, 15 trials measured writer commands at 72.5–160 ms (maximum 846 ms); the previously cited 67–160 ms (maximum 845 ms) was the IMMEDIATE-hold duration, not writer-command time. Four of the 15 trials committed. A wait for the writer slot or seal has no corresponding deadline in these work budgets. Protected seeds are checked on every sweep, and the cost of that repeated work has not been measured.
- Using the existing reclaim jobs/cursors, online writer requests are processed one transaction at a time, without piling up, through the shared submission slot. Attachments resume from the tombstone even if they are gone from the sidebar, under authority + a matching binding. The reclamation of ordinary rows, references, attachments, and the freelist is gradual, and an immediate shrinkage of the file size is not guaranteed. Vacuum is only the existing maintenance() / run_budgeted_vacuum. A full VACUUM and a forced WAL TRUNCATE that waits for readers are not added.
- Huge single rows, the whole-artifact GC, and the whole cleanup of scratch directories remain in the exclusive maintenance at startup (the cleanup of old owner rows was removed in PR 20). The online path does not directly delete scratch directories. No startup deletion confirmation is made to rescue huge closures.
- Maintenance does not add to the idle busy reasons, and does not process after the core has exited at idle_grace_secs=60. A short run alone leaves the backlog, and it resumes at the next activation. The stop order is stop new requests → the writer's response to requests in progress → producer join → storage barrier. No resident daemon is added.

New deletion confirmations are made only by the core. The old embedded startup wrapper is only for reclaiming already-confirmed tombstones/jobs, and does no owner decision, candidate search, or budget doubling.
