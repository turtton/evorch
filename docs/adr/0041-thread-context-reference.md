# ADR 0041: Reading other threads' conversations (thread_search / thread_grep / thread_read)

## Status

Accepted (2026-10-24). The user approved every design decision in this ADR (decisions a to i, the visibility model, and the Phase A design) as recommended.

Phase A (storage, runtime, and GUI for thread metadata) is implemented. The optional A-4 was not done. Phase B (full-text search over conversation bodies) went ahead after the Phase 0 measurement and a consultation with the user. Phase C (pointer injection and GUI-attached IDs) is out of scope.

The later addenda (2026-12-01 removal of `conversation_fts`, PR #1142 on accounting, and the 2026-10-30 sidebar sharing and thread IDs) are kept in their own sections at the end.

## Context

An agent that can read other threads' conversations can reuse past decisions and delegation history. Before this ADR, no path existed.
- `history_read` handles only `self` and `handoff:<run-id>`. A run ID or GUI thread ID is refused with `history_source_denied`, and the only remaining step is for the user to paste the content.
- `run_output` reads only direct children and the parent's output.
- Conversations are stored in SQLite (`run_contexts`, `usage_run_threads`, `review_evidence`, `user_questions`, and so on), but no table represents a thread. Thread definitions (title, project, archived state) exist only in the GUI's `sidebar.json`. The runtime cannot find thread-level information except indirectly, through run-name conventions and parent-child relations.

Two designs were ruled out. Allowing a read whenever a thread ID or run ID is correct is unacceptable, because IDs are guessable and conversations can contain secrets or private content. And giving the model raw SQL would bypass authorisation, secret removal, and output limits.

So the decision is to normalise existing conversation data and expose it as three read-only tools with permissions.

## Decision

### Overview

Three read-only tools are added to every role (decision h): `thread_search`, `thread_grep`, and `thread_read`.
- References in results use the form `run-…#<ordinal>.<block>`.
- Every output carries a note that conversation content is untrusted input.
- Output is limited to 16 KiB.
- Raw SQL is never shown to the model (decision g).
- Automatic injection of other threads' conversations, including pointers, is not done now (decision f; Phase C).

### Visibility model

A run can see the following set V(run), and nothing else:
1. its own thread;
2. threads with the same canonical `project_root`;
3. lineage: the source of a fork or rewind, and the children and origin of an escalation;
4. threads whose IDs the user has supplied (decision a).

A root without a thread (for example, one started from the CLI) sees only the project scope (2).

A refusal is the same whether the target does not exist or exists but is not visible. This prevents leaking existence. The text is fixed to one form: `thread_denied: <id> is not visible from this run; a thread outside your project becomes readable only when the user names its ID in this conversation`.

#### Decision a: when a thread outside the project may be read

A thread outside the project can be read only when the target ID (`thread_id` or `run_id`) appears **exactly** among the **human-originated evidence** in the lineage of the calling thread.
- Human-originated evidence is the `initial_prompt`, `host_chat`, and `user_answer` entries of `review_evidence`, and `trusted_thread_request`.
- `working_note`, `tool_result`, and other agents' messages are not evidence. This stops permission from being widened by strings that an agent wrote.
- A correctly shaped ID is not enough. Partial and prefix matches are not allowed.
- Naming a thread through a GUI attachment is handled in Phase C.

#### Decision b: escalation targets

An escalation target is treated as a child of the original thread, and each can read the other. Only the thread tools are affected. `run_output` and `wait` do not change.

### Thread definition and data model

#### Decision c: the source of thread definitions, and sync

- The source of truth for thread definitions is `sidebar.json`. The GUI mirrors it one way into the database `threads` table, once per second, the same interval as `usage_run_threads`.
- The runtime also writes `thread_id`, root run, `project_root`, and escalation lineage for the threads it starts or forks.
- Two writers (host and runtime) share each thread. Columns are merged with `COALESCE`, so the host's value is not overwritten by the runtime. A `source` column records whether a row came from `runtime`, `host`, or `backfill`.
- The project key is the canonical `project_root`. `ProjectId` is for display and completion only, and is not the key for permission decisions.

### Search

#### Decision d: search method

- Revision of 2026-10-30 (issue #374, PR #432): body search (Phase B) reads visible runs with a scope-first keyset scan. Chunks are at most 200 blocks or 1 MiB. After redaction, the runtime's matcher decides. The FTS5 trigram index is not used on the read path.
  - Per-row correlated `MATCH` was rejected, because its work grew with the number of scoped blocks rather than the number of results, and could not be capped by a scan budget. Maintaining the FTS5 index on writes continues for now. Dropping the index is a separate decision.
- Phase A does not use FTS. Phase B details are in its own section.
- `thread_grep` scans normalised text in a thread linearly.
- `thread_search` covers only metadata: title, user utterances, working notes, and final reports.

#### Decision e: child runs and tool results

- Child runs are included in search and scan by default.
- `tool_result` items rank lower, and `collapse_repeats` merges repeated identical content.

### Output safety (secrets and exclusions)

- All output passes through `SecretRedactor` (`crates/secret-guard`).
- Thinking and reasoning blocks are excluded.
- Images are replaced by a note, with no content.
- Every output carries the untrusted note.

### Relation to history_read

`history_read` still handles only `self` and `handoff:<run-id>`. Other threads are read with the thread tools. The two permission models are independent and are not mixed. The refusal message of `history_read` adds a one-sentence pointer to `thread_read` for other threads. The wording is adjusted so it does not contradict this pointer. The leading `history_source_denied` code and the existing "did you mean" hint are kept.

### Backfill

Existing data (run-context naming, parent-child relations, escalation requests, `usage_run_threads`, `thread_start_states`) fills `threads` and `thread_runs`. Rows filled this way have `source = 'backfill'`.

- The backfill runs **synchronously inside the v24 migration**. Basis: applying v24 to a real store copy (2.1 GB, 1,638 runs) took 2.4 to 7.3 seconds once, mostly for a full scan of events during escalation fill. The per-run normalisation p95 was 8.5 ms in the reference measurement. A one-time cost at first start was accepted.
- Old runs with a null `project_root` (687 in the measurement) are filled only when the root, parent, `usage_run_threads`, `thread_start_states`, or the configured working directory gives a deterministic answer. Runs that cannot be filled keep `project_root` null, and are readable only from the same thread scope or when the user supplies their ID (decision a). They are not visible under the project scope (2). In the measurement, no run had a deterministic fill. The 652 runs with a `usage_run_threads` row have only a `project_id`, which is not evidence for a canonical root.

### Staging (decision i)

| Stage | Content |
|---|---|
| Phase 0 | ADR and measurement |
| Phase A | storage, runtime, GUI. No FTS. `thread_search` covers metadata only |
| Phase B | full-text index over bodies (FTS5 trigram, later with the search path of decision d). Design in the Phase B section |
| Phase C | pointer injection and ID selection through GUI attachments. Out of scope |

## Phase 0 measurement

The real store was opened read-only (`mode=ro`) on 2026-10-24. The production database was not modified. The measurement set the following facts, which are kept here because later decisions rely on them.

- Normalised body text is about 295 MB across 1,638 runs (about 14% of the database file of about 2.0 GiB). About 91% of it is tool output and tool input (`tool_result` about 78%, `tool_use` about 13%). User and assistant text is about 6%, and system text about 2.6%. Truncating tool blocks would therefore shrink the indexed body substantially.
- FTS5 trigram index size on a 10% sample was about 3.4 times the body text. Naive extrapolation gave about 834 MiB for the full store, before truncation.
- Normalisation time per run was about 0.7 ms median and about 8.5 ms at p95 (Python reference). This is not a Rust performance figure.
- Null-root old runs (687) could not be filled deterministically (0 filled).
- Consequence: Phase B's visibility follows the Phase A `threads` and `thread_runs` rules. The index does not redefine visibility.

Phase B measurements (the truncated-body run, Phase B step 2) are summarised below. They produced the values in the capacity decisions (B-2 and the step limits).
- On a full copy (the SQLite online backup of the real store, read through a snapshot, and never written back), indexable runs were **703 of 1,857**. The other 1,154 were held as `provenance_unknown:legacy_unproven`. The unknown provenance was never assumed to be native.
- Truncated body totals about 188 MB (tool results about 58%, tool uses about 24%).
- The logical FTS and index cost was about 2.4 times the text bytes, and the full index about 708 MiB (about 3.9 times the text).
- The retention table at each `max_bytes` (a keep order by creation time, newest first): 256 MiB kept 456 runs, 512 MiB kept 703 runs (all indexable runs), 1 GiB kept the same 703. The oldest kept run at 512 MiB was from 2026-10-16. At 512 MiB, 703 indexable runs (about 364 MiB logical) are all kept, and no run is oversized. Even counting all runs as native (upper bound), about 51% stays within 512 MiB. The default is 512 MiB, provisional under decision B-2.

Capacity gate (step 5 start gate):
- Reserved headroom `R = 64 MiB`, from the largest foreground snapshot (about 20 MB) times a safety factor of 2, with a floor of 64 MiB equal to `max_wal_bytes`.
- Index work commits with FTS automerge disabled (`automerge=0`, `crisismerge=64`). Merges are separate steps, not inside commits. The default automerge pushed WAL past the limit and caused long foreground waits.
- Admission for each index commit is checked inside the writer, serialised with other writes, from measured file sizes plus conservative growth estimates. A commit that cannot bound its growth is refused.
- Foreground write latency budget (fixed before end-to-end measurement): p50 increase at most 5 ms, p95 at most 50 ms, max at most 250 ms. If the end-to-end measurement exceeds it, the step limit is lowered to 512 KiB and measured again. If still exceeded, the implementation is stopped and reported.

## Phase A design

### A-1 Storage

- The migration number is v24, the next after v23 at the time. The migration creates tables and indexes only. The body is not processed.
- `threads` holds: `thread_id` (primary key), `project_id` (display), `project_root` (canonical; the key for permissions), title, root run, chat role, parent thread, `lineage_kind` (`fork`, `rewind`, or `escalation`), fork point run and context length, escalation source run, archived and superseded flags, creation and update times, and `source` (`runtime`, `host`, or `backfill`). Indexes cover `(project_root, updated_at DESC)` and the parent thread.
- `thread_runs` maps run to thread, root run, and depth.
- Storage operations: upsert from runtime (with `COALESCE`) and from host, single-thread read, list by project (with cursor), children, thread of a run (resolved from `thread_runs`, then the naming convention, then the parent chain, which also rescues old data), and runs and context accessors.
- The writer gets a blocking upsert command and a non-blocking variant, so the GUI's one-second sync never waits for the writer. Saving a run context also updates `thread_runs` when it has a thread ID.

### A-2 Runtime

- Lineage is recorded at thread start and on fork and escalation.
- `meta/threads/` provides the three tools.
  - `thread_search`: metadata search with `words`, `phrase`, or `regex`, OR across the query list, `include_children`, and `updated_after`.
  - `thread_grep`: scans a thread's normalised text.
  - `thread_read`: returns a thread overview or messages, with the same visibility checks.
- Registration of the tools and their descriptions is part of the tool catalogue and cache tests.

### A-3 GUI

- The GUI shows the thread-definition sync status. The sync runs once per second and does not block the UI thread.

### A-4 (optional)

Not done.

## Phase B design

Phase B adds full-text search over bodies to `thread_search`. The plan was made after Phase A was merged (commit `5d23cab4`, PR #351). The original plan review items M1 to M6 and the follow-up review items R1 to R5 and S1 to S2 are reflected in the contracts below. This section is the authoritative Phase B record.

### Confirmed decisions

1. **B-1 default kinds.** The default `kinds` of `thread_search` are the existing metadata kinds (title, user, working note, final report) plus `conversation` (user and assistant text). `tool_use` and `tool_result` are searched only when named explicitly.
2. **B-2 capacity limit.** `[storage.thread_index] max_bytes` is provisionally 512 MiB. For 256 MiB, 512 MiB, and 1 GiB, the ADR records the kept runs (N of total), the oldest kept time, pending counts, and oversized counts. If 512 MiB were clearly wrong, it would be reported before merge. It is not clearly wrong (see the Phase 0 section).
3. **B-3 evicted items.** Raising the limit does not rebuild evicted indexes automatically. Only `reindex-threads --include-evicted` does. A new limit takes effect when the writer loads the setting.
4. **B-4 "old".** Measured by run creation time. Ties are broken by run ID in lexicographic order.

### Extraction contract (M1)

- The extractor (W1) lives in storage and takes the snapshot as `serde_json::Value`, because storage does not depend on providers. Provenance and the latest note are separate typed inputs. The measurement harness calls the same extraction and accounting API and does not have its own.
- A contract test (W4) checks that the runtime normalisation and the extractor agree. The comparison is on `(ordinal, block_index, kind, text, truncated)` after redaction and UTF-8 truncation, excluding image placeholder notes (identified from the structured content type, not by text) and classifying `is_error` as `tool_error`. Ordinal and block index are not adjusted, and a hash alone or a text prefix alone is not enough.
- Per kind:

| Kind | Indexed content |
|---|---|
| user and assistant text | full text |
| working note | the latest `seq` per run from `run_ledger`, in full. Empty bodies create no block. Position is `note_seq`. |
| tool_use input | redacted, serialised to JSON, first 4096 bytes |
| successful tool_result | the known text parts, first 2048 bytes |
| error tool_result | full text, kind `tool_error` |
| system, reasoning, thinking, images, Anthropic raw blocks, compaction, unknown blocks | not indexed |
| malformed JSON | the whole run is held |

- Ordinal counts all non-system messages from 0. Block index is the 0-based position in the original content array. Neither is compacted after exclusions.
- Order: redact structured input, convert to text, redact again, truncate at a UTF-8 boundary, hash, store. `truncated` is set only when text was actually cut. No secret appears in diagnostics or events.

### Provenance saving and updating (R1)

Current code (at the time) had no per-message provenance. The contract below creates it.

- A sidecar table in the same database holds, per run, the snapshot revision, snapshot hash, format version, status, reason code, and a versioned JSON map. Each successful snapshot save increments a per-run revision (new runs start at 1; old snapshots migrate to 0). Migration never marks old snapshots as provenance-verified.
- The map records, for each non-system message and block: raw and ordinal positions, origin (`native`, `continuity_copy`, or `fork_copy`), the copy source (a conversation position, a working-note sequence, or frozen history), and the fork boundary. Generated boundary blocks are marked as excluded. Checkpoint summaries are a separate array and are not extracted as conversation. No body or secret is copied into the map.
- The hash covers the redacted messages JSON and checkpoints JSON, each with a big-endian 64-bit length prefix (SHA-256, lowercase hex). Re-serialisation is not assumed to be identical.
- **One writer command is the atomic boundary.** The repository API saves in one transaction: the redacted snapshot, thread binding, sidecar, source-revision increment, and state transition. The evidence and reference-consumption branch calls the same API inside its own transaction. A receipt is returned only after commit. On failure, everything rolls back, and the prepared context and provenance are not installed. Appending or clearing a working note is also atomic with its source-revision and state update, but does not change the snapshot revision.
- Position maps are kept as follows across paths:
  - **Normal append and continuity:** existing positions are kept. Only the exact position of an inserted continuity block is marked `continuity_copy`. Matching is by identity, not by text equality.
  - **Fork and rewind seeds:** pinned to the source revision read. Both the raw prefix and the map are cut at the same point. Copied blocks are `fork_copy` and keep their original positions and origins. Native appends after the fork point are not excluded.
  - **Compaction and model switch:** while raw history is kept, the position map does not change. Checkpoints are added together with the saved map. Generated boundary positions are marked. A future path that replaces raw history must provide a full old-to-new mapping, and otherwise is not treated as settled.
  - **Restore and restart:** the snapshot and sidecar are read in one transaction, and revision, hash, and all positions are verified before restoring together. A safe prefix cut applies the same cut to the map.
- Copy exclusion is a **filter at extraction time only**. Stored messages are not deleted, and positions are not compacted. The same sentence said natively in another message stays as a separate position.
- Old data can be treated as settled only when either (a) the matching revision and a complete map verify, or (b) a structured generation record tied to the snapshot proves each position's native or copy status and the transformation history. The evidence is recorded in the sidecar. Having fork metadata, having no metadata, a matching body, or current boundary values alone are not enough.
  - Old snapshots (revision 0, no sidecar) are derived inside storage. They qualify only when the descriptor has an **explicit empty continuity** (`inherited_note` null and `sources` empty) and the thread binding and root lineage agree. Missing continuity fields are not settled. Non-empty continuity without a recorded insertion position is held.
  - Derivation checks the stored revision, and does not re-promote new-format or unknown sidecars using old metadata.
  - A follow-up thread that carries the full history into a new run is handled as follows: a root with `review_lineage_edges.child_run_id` but no saved copy boundary is `lineage_unverifiable`. Absence of root-thread information does not make a run native. Child runs require every parent link and matching thread, depth, and root.
  - Fork and rewind roots must verify the stored fork point run and context length. The boundary is counted over non-system raw messages. It must be positive, fall within the range, be a completed assistant turn, have checkpoint ranges inside the raw history, and have an existing source run. The prefix can be `fork_copy` and the suffix `native`, because compaction preserves raw history. A fork boundary is not reapplied to child runs.
  - Unknown reasons are separated in measurement (`continuity_missing`, `fork_boundary_unverifiable`, `continuity_boundary_unverifiable`, `lineage_unverifiable`, `invalid_snapshot`), while the public reason code is `legacy_unproven`.
  - Evidence is bound to the snapshot hash and structured record IDs. Writes to the sidecar and source revision happen in the discovery writer transaction. Reads alone do not change the database.
- Unprovable items get sidecar status `unknown` and index state `blocked` with reason `provenance_unknown`. Detailed reasons are `missing_sidecar`, `snapshot_mismatch`, `incomplete_map`, `legacy_unproven`, and `unsupported_version`. Bodies are not excluded by guesswork. The run's conversation index is held, and counts are reported by reason. A new snapshot does not promote unknown existing positions to native. Correcting a sidecar with evidence advances the source revision.
- Interfaces (ordered step 1 fixes the types, errors, and fixtures): W1 owns `SnapshotProvenance`, `SnapshotWrite`, `SnapshotBundle`, atomic `save_snapshot_bundle` and `load_snapshot_bundle`, and the shared `extract_index_input`. W4 creates the map at every generation and transformation path and passes `SnapshotWrite`. W2 calls W1 in a single writer command and returns the receipt. W4's restore and W2's extraction job read the same `SnapshotBundle`. **W2 must not re-infer provenance from body text.**

#### Shared Rust boundary for storage (ordered step 1)

The types live in the public `storage::thread_index` module. This is the contract, and does not mean the migration, writer, job, or search is implemented.

- `SnapshotProvenance` carries run, revision, hash, format version, status, and map. `ProvenanceMap` version 1 holds the raw message and checkpoint counts and the position of every non-system message and block. `BlockOrigin` is native, continuity copy, or fork copy (with the original origin and fork boundary). `CopySource` is a tagged enum over message, working note, and frozen history. The body is never duplicated.
- `IndexInput` takes the value plus separate provenance and latest run-ledger entry, and the revision, hash, and checkpoint count in the same transaction. Fetching the value alone is not proof of provenance.
- `extract_snapshot_bundle` parses the canonical JSON and verifies the stored byte hash. `extract_index_input` is the shared extraction API, returning full-text `IndexBlock` and `ExtractedIndexInput`, and fixed-reason `ExtractionError`. Malformed input or a broken known block shape holds the whole run. Unknown blocks are excluded. Image-only tool results create no block.
- `GuardedReference` and `GuardedSource` are versioned, with message and working-note as separate variants. `resolve_guarded_reference` reads the source of truth after authorisation. It returns one of `Message`, `WorkingNote`, `StaleReference`, `SourceDeleted`, or `UnsupportedVersion`. A message result comes from the bundle at its original position, not from indexed text. A note result returns only the latest non-empty sequence.
- `IndexState`, `IndexEvent`, and `IndexRunStatus` represent R2's states and inputs. `ThreadIndexRepository` owns header discovery, success and failure commits, eviction, and deletion of source. `IndexCommitGuard` checks lease, epoch, expiry, source revision, version, generation, pending state, source presence, and request target.
- `ThreadIndexControl` offers `submit_request`, `request_status`, `cancel_request`, `acquire_lease`, `heartbeat`, `release_lease`, and `step`, as the common entry for the writer and the reindex command. Time is passed in explicitly.
- `IndexCapacity::capacity_status(PlannedGrowth)` and `apply_index_settings` are the intake boundary for capacity. The settings receipt returns the applied generation, which takes effect in writer command order.
- `AccountingPolicy` and `IndexAccountant::account_index_input` define logical charging. Logical charge is text bytes plus attribute bytes, plus per-block and per-run costs, plus the FTS coefficient (later removed; see addenda). Zero denominators and overflow are errors. Logical charge is not a physical growth estimate.

### Schema (v25) and atomicity (M3)

- Version v25 is free at the time. The migration creates tables, indexes, and triggers only.
- `thread_index_runs` holds one row per run: state (`pending`, `indexed`, `retry_wait`, `blocked`, `evicted`, or `deleted`), source and indexed revisions, source hashes and note sequence, provenance, extractor, and accounting versions, timestamps, text bytes, block count, charged bytes, priority, attempts, next attempt, blocked reason, last error code, and source presence.
- `conversation_blocks` holds the block text with a unique key per run and source key. Writes use `ON CONFLICT DO UPDATE`, not `INSERT OR REPLACE`. Keys that disappear are deleted.
- The FTS table (trigram, external content, `columnsize=0`) is synchronised by triggers, like the memory FTS table.
- Control tables hold the lease (owner, expiry, fencing epoch), requests and request targets, and the discovery resume position. Each run has a work generation and records the extractor and accounting versions used.
- Replacement of an index entry is checked inside the commit transaction: lease epoch and expiry, source revision, work generation, pending state, source presence, applied versions, and the request target if one is attached. If any has changed, the result is discarded. Changes, FTS, aggregation, state, and request results are updated in one transaction. Eviction, deletion, and explicit reindex advance the generation, so late commits are rejected.
- Deleting a source removes its blocks, FTS, and aggregation, and keeps a tombstone. Discovery never revives it.
- Hash equality does not skip position updates.
- Acceptance includes an FTS integrity check.

### State transition table (R2)

The table gives the outcome of each event in each state (pending, indexed, retry-wait, blocked, evicted, deleted). The important rules are:
- A same-revision rediscovery or restart changes nothing.
- A raised limit or a re-imported setting changes nothing.
- A new snapshot, note, or provenance revision resets pending and attempts for states that are not evicted or deleted. Evicted entries stay evicted (decision B-3), and deleted stays deleted.
- Explicit reindex resets pending and attempts, except that deleted stays deleted. With `--include-evicted`, evicted entries also reset.
- A change in extractor version re-extracts non-evicted and non-deleted entries. A change only in accounting version re-accounts from stored text sizes without re-extracting, and evictions then follow the two-step contract.
- Successful commit goes to indexed and is refused in every other state.
- A transient extraction failure adds an attempt, goes to retry-wait for fewer than five attempts, and to blocked on the fifth.
- Deterministic failures such as unknown provenance go to blocked, with the reason stored.
- Capacity pause and index stop keep the state and do not add attempts.
- Logical eviction, oversized, and physical reclamation move the entry to evicted and remove its index rows.
- Deleting the source moves to deleted with source presence false. A new source appearing after a tombstone is recorded as `source_after_tombstone`, and run IDs are never reused.
- A failed or blocked save uses the same epoch, revision, generation, state, and request guards as a successful commit.
- Logical eviction is a budget tool for keeping `max_bytes`. It does not guarantee the file shrinks immediately.

### Job (M2)

- At start, discovery scans run headers by keyset without reading bodies. It applies the state table, and stores attempts and states for retried and blocked entries. It processes new runs first.
- Idle time is preferred. However, after 32 ordinary commands or 100 ms, one step always runs.
- Extraction runs outside the writer with parallelism one. It reads a `SnapshotBundle` in one read transaction. Commit rechecks all guards.
- With no pending work, the index is disabled, capacity is short, or retry is waiting, the job does not wake the writer every 10 ms. It waits on a backoff probe (minimum 100 ms, maximum 1 s) and on capacity notifications.
- Retry: starts at 1 second, exponential up to 5 minutes. Five failures on the same revision block it, and later runs continue.
- Measure how long a huge run keeps foreground writes waiting.

### Limits and capacity (M4)

- `max_bytes` is a budget over logical accounting: text bytes plus attribute and index costs plus the FTS coefficient. `accounting_version` is stored, and coefficients are set by measurement.
- Physical sizes (`dbstat`, freelist, database and WAL) are measured separately.
- When over budget, eviction goes in order of creation time ascending, then run ID ascending. A new index is never evicted to make room for backfill of older runs.
- A single run over the whole limit is marked `evicted(oversized)`.

Physical reserve and admission (R3):
- Let `H` be the hard database limit, `P` the total file size (database, WAL, SHM), and `F` a conservative bound on the foreground growth of a canonical transaction. The reserve is `R = max(R_floor, ceil(safety_factor × F))` for canonical writes. `R_floor > 0`, `safety_factor >= 1`, a resume hysteresis `J > 0`, and a per-step write limit come from measurement in step 2. They must be recorded in the ADR with their basis **before step 5 starts**. Measured maxima are not treated as universal upper bounds, and inputs beyond them stop the index and are re-evaluated.
- Immediately before each index commit, inside the writer, serialised with other writes and with a write transaction held, `P` is measured again. The commit's growth bound (`G = G_db + G_wal + G_shm`) is derived from expected text, attributes, FTS pages, page rounding, and WAL frame growth, including rewritten old pages. Logical bytes to be deleted are not counted as physical space. If the growth cannot be bounded, admission refuses with `growth_unbounded`.
- Index writes stop when `P + G + R >= H` or `WAL + G_wal >= max_wal_bytes` (equality counts as a stop). They resume only when `P + G + R + J < H` and `WAL + G_wal + J < max_wal_bytes` after re-measurement. If the reserve cannot be met, the index is treated as disabled, and canonical data takes priority. Changes to the limits take effect from the writer's loading of settings.
- When admission is refused **only because of the WAL**, the rejected transaction ends, and a non-blocking `wal_checkpoint(TRUNCATE)` is tried (busy timeout zero, restored afterwards). If the checkpoint was blocked by a reader or the checkpoint lock was busy, the job enters a **time-limited WAL wait** rather than pausing. The start of the wait is stored durably, so restart or owner change does not extend it. During the wait, the job does not hold an immediate transaction. Retries use the non-blocking probe (100 ms, doubling to a 1 s cap, or earlier on capacity notification). Only a fully successful probe leads to a new immediate transaction, which measures WAL, database, and SHM again, rechecks the lease, revision, generation, request guard, and the commit's `G`, then retries admission. At most one WAL checkpoint per step (reclamation checkpoints are separate). If the checkpoint fully succeeds but the WAL alone still refuses, or the refusal has another cause, the job pauses at once. The limits `H`, `max_wal`, `G`, `R`, and `J` are not relaxed. A terminated request's gap is never rewritten by a later success.
- Diagnostics record the reason and adjustment, sizes, the reserve, `J`, the operation and its `G` values, and the limits in force. Bodies and SQL parameters are not recorded.
- The index reserve is an admission limit on the index, not a stop threshold for canonical data. Canonical snapshots, notes, and events can still use the remaining headroom, and canonical stops are decided by the shared hard-limit check. An index pause is not propagated to `writes_suspended`.
- **Logical eviction** keeps `max_bytes` by deleting index rows. It does not shrink the file immediately. **Physical reclamation** starts only on a database-size pressure event (including a reserve shortfall that causes a preventive stop). Other limit kinds do not start it. Logical headroom does not skip physical admission. Each pressure event runs at most two cycles: budgeted index deletion, checkpoint, incremental vacuum if `auto_vacuum` allows, then re-measurement. Deletion and reclamation writes are also admitted against the reserve. With `auto_vacuum=NONE`, incremental vacuum has no effect, and full `VACUUM` is never automatic.
- After two cycles without reaching resume conditions, the job records `reclaim_exhausted`, or `wal_reader_pinned` if a reader holds the WAL, and stops index creation. It does not retry reclamation in short cycles. After a reader releases, capacity is changed, or cleanup runs, the condition is rechecked, and the stop is lifted only if the conditions hold.
- The capacity status API (owned by W2) returns `Normal`, `IndexPaused(reason)`, or `SourceSuspended(reason)`, with database, WAL, and SHM measurements and the reserve. The existing writer's capacity error is not parsed to decide recovery.

### Runtime search (M5)

- `kinds` are the existing metadata kinds plus `conversation`, `tool_use`, and `tool_result`. The defaults follow B-1. Several matches at the same position merge into one.
- Existing semantics are kept: queries are OR-ed, `words`, `phrase`, and `regex` modes, `include_children`, and `updated_after`.
- Visibility is decided first. Then the indexed bodies of visible runs are scanned in scope-first keyset order. Neither "search the FTS first, then filter by visibility" (S2) nor per-row correlated `MATCH` is used.
- Storage reads chunks of at most 200 blocks or 1 MiB, and the runtime matches redacted text. Differences between `words`, `phrase`, and `regex` live in the matcher only, so short terms use the same scan path.
- The scan budget counts blocks examined and bytes read (2,000 blocks or 4 MiB). It does not count SQL candidates. When the budget is reached, the result is `partial: true` with a `next_cursor`. An empty thread list still continues if there is more.
- A one-block lookahead means the fetched bytes may exceed the budget by up to one block. Each statement finishes within one chunk, and no read snapshot is kept across chunks.
- Cursors are versioned and include the caller, scope, normalised conditions, and tamper detection. The resume point is `(run, next unscanned block ID)`, bound to the run's source revision and the thread's run set with a coverage digest. Permission is rechecked every time. A thread with 101 or more runs can still be paged.
- An index whose source revision does not match is excluded from hits and counts.
- Hits carry `truncated` and the source revision. Guarded references are tagged locators with version and source kind, rechecked on each use. Unguarded references keep working as before.
- Message locators are `(run_id, snapshot_revision, source_revision, ordinal, block_index)`. `thread_read view=messages` still normalises the canonical snapshot, and is not changed to return indexed text. The read checks the revision and position in one read transaction. A mismatch is `stale_reference`. A match returns the block from the original snapshot, within the usual display limits.
- Working-note locators are `(run_id, source_revision, note_seq)`, and are not disguised as conversation positions. `thread_read` resolves guarded notes only when the sequence is the latest one for the run and the body is non-empty. An updated or cleared note is `stale_reference`. A deleted source is `source_deleted`. Clearing appends an empty note with a new sequence, which advances the source revision.
- Statistics cover only the visible scope: indexed, pending (including retry and blocked), evicted, and missing. `unindexed = pending + evicted + missing`. `backfill_in_progress` is also returned.
- `thread_grep` keeps scanning the canonical data and does not depend on the index.
- The tool description is updated, and the cache-contract test fixtures are updated with it.

### CLI and ownership (M6)

- `evorch reindex-threads [--db] [--project] [--since] [--include-evicted] [--wait]`.
- The GUI and the CLI use one request, lease, and step API. No CLI-only update path exists.
- The database has a single lease with a fencing epoch and heartbeat. An expired lease can be taken over.
- `--include-evicted` still obeys the limit (decision B-3).

Request contract (R5, fixed at step 1):

| GUI owner at intake | `--wait` | Behaviour, response, and who continues |
|---|---|---|
| present | no | the request is stored, `accepted` and a request ID are returned. The GUI owner continues through the common step. |
| present | yes | the request is stored, and the CLI waits for the terminal result. The GUI owner does the work, and the CLI does not run it twice. |
| absent | no | the CLI takes the lease and runs the same steps in the foreground to a terminal result. It does not return an early accepted-only response that leaves no processor. |
| absent | yes | the CLI runs and waits as owner until terminal. |

"Absent" means no other owner. A separate CLI holding a valid lease counts as a GUI owner. Races between intake and lease acquisition are resolved by the fenced API.

- `submit_request` fixes the target set in one transaction. Targets are run, source revision, extractor version, and accounting version, selected from source headers that match `--project` (canonical match) and `--since` (lower bound on the source update time). Evicted entries are included only with `--include-evicted`. Deleted entries are excluded and reported as a count. A target deleted after being fixed becomes a gap. Zero targets complete at once.
- New runs after intake are not added. A target whose source is updated before terminal is not required to reproduce the old snapshot. It becomes a `superseded` gap, and the new revision is left to the ordinary job. A processed target is not reset to unfinished. The terminal transaction rechecks, and it settles success or a gap. A change in version becomes `version_superseded`. Fixed targets are never rewritten. Terminal results are not changed by later source updates.
- A target is successful if it is newly processed, or if an existing commit at the same revision and version is confirmed. Retry and recovery of blocked or evicted entries follow R2. The validity token is request, target, and work generation. Late commits for canceled, terminal, or superseded targets are rejected. An ordinary job's success may count toward a target, but the same rechecks apply.
- Several requests on the same run, revision, and version share the work. An explicit reindex that advances the generation also updates the generation mapping for every live target, in the same transaction, to reject old jobs. Cancelling one request does not cancel others.

| Request result | Meaning |
|---|---|
| accepted | stored, and handed to another owner. A non-waiting response. Does not mean completed. |
| completed | every fixed target succeeded at the same revision and version (or there were none). |
| completed_with_gaps | every target succeeded or reached a reasoned terminal state, and one or more gaps exist. Gaps include blocked (unknown provenance, five failures), capacity paused, capacity wait expired, oversized, evicted by budget, deleted after fixing, and superseded. Counts and reasons are returned. All-gap is not failed. |
| failed | invalid arguments, database unavailable, request or lease not storable, or an unrecoverable control failure. This is kept apart from ordinary target failures. A failure before intake has no request ID. After intake, the failure is recorded. |

- A request does not wait indefinitely for capacity to recover. Targets refused by physical admission for reasons other than the WAL remain `capacity_paused` gaps. When the WAL alone is the reason and a checkpoint race was observed, each request waits until `max(wal_wait_since, created_at) + 5 minutes`, and its targets stay pending during that time (accepted and `--wait` requests continue). If capacity has not recovered by then, pending targets become `capacity_wait_expired` gaps, and the request terminates. The expiry check, the latest pending-set check, the gap conversion, and clearing the since value happen atomically in one immediate transaction. After every request's deadline, the job moves to the ordinary pause, and resumes only through the strict `+J` recheck on capacity notification. Exception: new requests accepted during a WAL wait or WAL pause are kept pending, not gapped immediately. They lift the existing WAL pause and begin a new wait episode. A request accepted by another process is also treated the same way, as the current owner notices pending requests when it renews the lease. Index-disabled and database-size pauses keep the existing behaviour of gapping at intake. Disabling the index gaps all waiting requests at once. A terminated request's result is not changed by later recovery. Ordinary pending entries stay. Oversized stays evicted, blocked stays blocked, and deleted stays deleted.
- If the owner dies while a request waits, the request, targets, and attempts remain in the database. A waiting CLI can take over after the lease expires, using compare-and-swap. The winner (a new GUI or CLI) resumes unfinished targets under a new epoch. Commits from the old epoch are rejected, so results are never counted twice. If the waiting CLI stops, the request is not cancelled, and the next owner continues.
- If the only owner dies after an accepted-only response and no CLI waits, no hidden daemon is started. The request waits durably, and resumes the next time an owner starts. A common status API lets the CLI report the request ID and the absence of an owner. An interrupted wait is never reported as failed or completed.

### Ownership and order

Each shared file has one owner. Other workstreams send proposed APIs or fixtures, and do not edit the same file at the same time (S1).

| Owner | Files and responsibility |
|---|---|
| W1 storage core | storage run, index, and read modules; migrations; repository modules for thread index, run context, and run ledger. Provenance types, schema, extraction and accounting, state SQL, and request persistence. The read module's bundle and guarded-reference wiring is W1 alone. |
| W2 writer | writer and writer state, and the new job module. Writer commands, the capacity API, lease and step, and settings intake. Only W2 edits the storage-internal wiring. |
| W3 config | storage config and the config crate's setting types, strict validation, defaults, and saving. Setting values and their application API are step 1, and the real wiring is step 7. |
| W4 runtime | thread meta tools (read, normalise), the spec module, the agent loop, context, continuity, restore, the chat-restore path, thread lineage, compaction, and their contract tests. Producer-side provenance and guarded note resolution. |
| W5 CLI and app wiring | the CLI entry, the reindex command, the actual GUI storage startup path, and GUI state and storage-settings modules. W5 alone wires the settings type from W3 into W2's intake API. Additional wiring files must be added to this table at step 1. |
| W6 measurement and ADR | the measurement harness and this ADR. It calls the W1 extraction and accounting functions, and does not write its own extractor or coefficients. |

Order of steps 1 to 9 (cited in code and older notes as 順序 1 to 9):
1. Fix the contracts: R1 storage format, revisions, all transformation paths, W1/W2/W4 APIs and fixtures; R2 transitions and commit guards; R3 capacity API and formulae; R4 comparison representation and locators; R5 request and owner table; setting types, APIs, and single owners. Not complete while open items remain.
2. Measure with a minimal extractor. Requires step 1. W1 builds its extractor first, and W6 calls it, to establish the indexable population. Until step 3's provenance persistence exists, measurement uses verified fixtures and provably settled old data only.
3. Migration, extraction, and state transitions. Requires step 1. Implement R1 atomic save and restore and R2 transitions, and verify with fault injection.
4. Atomic replacement.
5. Job, lease, and limits. Before it starts, the coefficients, physical reserve, `J`, step limit, and foreground wait allowance from step 2 must be recorded in the ADR. If the basis is insufficient, return to step 2. Do not start with values undecided.
6. Search, cursors, and references.
7. CLI, settings, and spec wiring. Wire the types and request contract fixed at step 1. Do not defer API design to this step.
8. Verify on a copy of the real store.
9. Finish the ADR.

### Test policy

No fixed sleeps. Time is injected, steps are driven explicitly, and waits use commit notifications, barriers, or channels. Test coverage includes boundary sizes of extraction, UTF-8 cuts, secrets spanning a cut, old data with secrets, exclusions, same-sentence native and copy positions, note change and clear, index diffs, fault injection with rollback, restart, FTS integrity, source deletion and tombstones, job progress, retries, capacity limits, huge runs, reverse order, reader pinning the WAL, search with 101 or more runs, short terms, `LIKE` escaping, Unicode, regex continuation, output truncation at 16 KiB, tampering with cursors, scope changes, stale guarded references, owner races (GUI and CLI, double start, abnormal exit, a stale owner's commit after lease theft), and CLI flags with accepted versus completed.

Required acceptance cases from the follow-up review include: a native duplicate sentence after fork, compaction, and restart must not be excluded by mistake; each snapshot-save boundary must be fault-injected so that only the complete old or complete new bundle is visible, never a partial save; and restore and safe-prefix cuts must keep positions.

## Alternatives

- **Accept any correctly shaped ID.** Rejected. It allows cross-project reads through guessable IDs.
- **Index everything from the start.** Rejected. The storage and update cost would be paid before demand is known. Phase B decides after measurement.
- **Let the model run SQL.** Rejected. It bypasses authorisation, secret removal, and output limits.
- **Add other threads' sources to `history_read`.** Rejected. `history_read` serves the run's own history and explicit handoffs. Thread-level permissions, search, and summaries are different requirements, and mixing the models would confuse permissions.
- **Extend `run_output` and `wait` to escalation targets.** Rejected. The impact is large, and it changes existing behaviour. Only the thread tools are affected.
- **Inject pointers from Phase A.** Deferred to Phase C, until the need for references and the operation of permissions are confirmed.

## Consequences

- Every role can read other threads' content. A mistake in visibility becomes a leak of conversation. The decision is centralised in one visibility module, with one fixed refusal text, and is covered by acceptance tests.
- `threads` has two writers (host and runtime). Column-level `COALESCE` and `source` reduce conflicts, but `sidebar.json` and the database can still disagree. The thread overview notes the disagreement.
- Conversation strings are untrusted input. The untrusted note does not guarantee that the model will not follow them as instructions.
- Phase A has no body index, so `thread_grep` can be slow on large threads. Phase B was decided from the Phase 0 measurement and use after Phase A.

## Measurement and verification limits

- The root or child run's termination reason from `thread_read` is returned only for runs currently registered in the live runtime. For stored-only runs, the stored phase is returned, because the storage terminal summary does not keep the reason. This is noted in the tool description.
- The Phase 0 normalisation timing is a Python reference, not Rust performance. The full-index size is an extrapolation of a 10% sample's database file, including SQLite overhead, so it does not guarantee the full index's real size.
- **Search latency is a reference metric, not a merge blocker** (user decision, 2026-10-26). The p95 < 300 ms target is kept with its exact comparison method. A tool-condition p95 of about 3 s and a 17-page drain of about 33 s were accepted, because search is infrequent. Latency alone does not stop a measurement or fail a resume or an aggregation. Correctness, the exact hit set, coverage, classification, output limits, backfill progress and duplicate checks, the existing 120 s watchdog, and capacity errors remain blocking.
- **Earlier failures are kept, not rewritten.** The first warm/off ASCII p95 of 1,589.601 ms, and the tool warm/off p95 of 4,801.174 ms under the old latency gate (old sort path, `c33cd88f`), remain as evidence of failure under that gate.
- **Final S8 cell results.** Backfill off: all 14 cells (7 classes, warm and cold) PASS on binary `3ca7f672`. The search path is unchanged up to binary `8bffe9d0`, so these results are inherited. Backfill on: 10 cells PASS on `8bffe9d0`. Phrase warm and cold FAIL with `IndexPaused(WalLimit)`. Tool warm and cold FAIL with `runtime_deadline` (120 s watchdog per drain). Tool warm also fails without CPU load, and the backfill-off drain took about 43 s.
- **Known constraint accepted by the user.** Slow searches (phrase, tool) that overlap background backfill can pause on the WAL limit or reach the runtime deadline. This is recorded as a known constraint, not a pass. The WAL pause was addressed by a bounded wait with automatic resume (#373 / PR #433). Scan work was bounded in #374 / PR #432. Those figures are synthetic release-build results, not an S8 pass.
- **Unverified range.** The incomplete tool searches recorded no mismatch, but they could not verify the full correct hit set or coverage. Failed cells are not read as passes. S8 re-measurement needs a newly approved backup. None exists on the host, and the live database is not substituted. The harness's backfill cadence (heartbeat and idle 1 ms per step) differs from production (heartbeat and idle 25 ms to 1 s), so re-measurement must account for it.
- **Capacity coverage.** In the strict run over all 1,857 runs, 690 runs were indexable, 1,154 were held as provenance-pending, and 13 were step-oversized. The coverage limit is therefore a design outcome, not a measurement error.
- **Foreground write latency** was checked against the gate fixed before end-to-end measurement (Δp50 ≤ 5 ms, Δp95 ≤ 50 ms, Δmax ≤ 250 ms). With the copy synced before measurement, all four pairs passed; the largest increases were 40.2 ms at p95 and 115.7 ms at max. Quiet runs without the sync failed in four pairs. Dirty copy writeback is suspected, but other causes were not excluded, so the attribution is not proven.

## Addendum (2026-12-01): removal of `conversation_fts`

The production search path reads `conversation_blocks` with a bounded scan and verifies with the runtime's matcher. The trigram `conversation_fts` table was no longer read on the production path, but triggers still updated it on every block write. In a real database, `conversation_fts_*` was about 602 MiB, about 3.1 times the body text (about 194 MiB).

- Migration v88 drops the three triggers on `conversation_blocks` and then drops `conversation_fts` with its shadow tables. `conversation_blocks` and the bounded scan are unchanged. Pre-v1, so no migration layer is added.
- The FTS candidate path in storage, its filter, router and tokenizer prefilter, and the writer's FTS merge maintenance were removed.
- The FTS measurements, schema, and decisions in the Phase 0 and Phase B design sections are kept as historical records. They are no longer the specification (**retired**).
- The logical accounting's FTS coefficient was not changed at this point. Its removal is handled in the following addendum.

## Addendum (PR #1142): logical accounting update

The earlier statement "the FTS coefficient is unchanged" is a historical record. PR #1108 removed `conversation_fts`, and PR #1142 removed the FTS coefficient from logical accounting. The current `ACCOUNTING_VERSION` is 2.

## Addendum (2026-10-30): sharing `sidebar.json` across processes, and thread IDs (PR #415)

### Context

Decision c treated `sidebar.json` as the source of truth, mirrored one way into the database. That assumed a single GUI process. Several GUI processes saving the same `sidebar.json` overwrote each other's changes. Thread IDs were sequential (`thread-<count+1>`), so separate processes could create different threads with the same ID, which mixed the mirror and the thread tools' references. The attach-time event sync is recorded in ADR 0024's addendum of the same date.

### Decision

1. **`sidebar.json` is shared by all GUI processes.** Saves are read-merge-write under an exclusive `<file>.lock`. The lock waits only a few milliseconds (three tries, 5 ms apart). If it cannot be taken, the save is deferred and retried on a later frame. **A save never happens without the lock.** The file is replaced atomically (temporary file and rename).
2. **The base is the last content that matched the disk.** On save, the base is what the process itself last wrote (its state before merge). On import, it is what was read from disk. When the file's stamp (length, modification time, inode) differs from the last recorded stamp, or an import is pending, the disk is read and `merge(base, local, disk)` is written. Otherwise the local state is written. If the merge fails (unparseable or invalid), a warning is shown and only this process's state is saved. If the merge result differs from local, an import becomes pending.
3. **Merge rules** (`merge_three_way`, `merge_keyed`). Projects and threads are matched by ID.
   - A record changed by only one side follows that change. If one side is unchanged from base, the other side's version applies, and deletions propagate the same way. If the other side changed, the change wins over deletion.
   - A record changed on both sides is decided field by field. A field that local changed from base takes the local value. Otherwise the disk value is taken. Where both changed, local wins.
   - `run_ids` is the union (local order, then disk-only). `updated_at` is the maximum.
   - Selection state (active thread, selected project) always comes from local.
   - If one side created a thread in a project and the other deleted the project without changing it, the project is restored.
   - Local order is kept, with disk-only records appended.
   - User messages (by `id`, or a key derived from content for the old format) and composer drafts (by `draft_id`) are merged with the same rule. Where both changed, local wins.
4. **Other processes' changes are detected and imported.** Each poll checks the stamp. A changed stamp leads to reading the file and applying `merge(base, current local, disk)` to the current state. A process's own saves record the post-save stamp, so they are not re-imported. Active thread, selected project, and composer text are not moved by an import. Stamps are read after events are fetched, so a thread that another owner saved to the sidebar before writing its events is visible in the sidebar when those events are read. Unsaved local changes (a deferred save) keep the disk content as base, and are written at the next save. An import also seeds branches for newly known threads, shows new user messages, reloads history when a displayed run later binds to a thread (ADR 0024's addendum, Decision 5), and updates draft banners and project trust.

#### Relation to decision c (echo suppression)

5. **Decision c (`sidebar.json` is the source of truth) is unchanged.** What changed is that several processes now merge into the same source of truth. There is still no path from the database `threads` back to the sidebar, and the mirror remains one way. Mirror rules (`COALESCE`, the `source` column, one-second sync) are also unchanged.
6. **The mirror does not resend what was imported (echo suppression).** A definition saved by another process was already sent to the database by that process's own mirror. A thread definition changed by an import is recorded as already sent, and this process does not resend it until it changes again. This prevents the same definition being written repeatedly by several processes.

#### Thread IDs

7. **A thread ID is `thread-` followed by eight random lowercase Crockford base32 characters (40 bits).** The alphabet is `0123456789abcdefghjkmnpqrstvwxyz` (no `i`, `l`, `o`, or `u`). If the OS random source is unavailable, the ID is built from time and process ID. A generated ID that collides with an ID known to the process's sidebar is regenerated. Collisions with IDs created concurrently by other processes are not coordinated. The 40-bit random space is relied on.
8. **Fork and rewind IDs also get a random suffix to be unique.** A fork is `<source>-fork-<8 characters>`, and a rewind is `<version root>-v-<8 characters>`. A collision is regenerated.
9. **The default title `thread-N` is for display, not an ID.** New threads still get the default title `thread-<count + 1>`. It may repeat, and is never used as an ID.
10. **No migration of existing IDs** (pre-v1, AGENTS.md compatibility policy). Sequential IDs such as `thread-1` remain as ordinary string IDs.

### Consequences

- Several GUIs creating or editing threads at once no longer lose each other's changes to a later save. Conflicts resolve field by field with local winning, and independent record-level changes are both kept.
- A save waits for the lock at most as two 5 ms sleeps, so the UI thread is blocked for a few milliseconds at most. While the lock is unavailable, saving is deferred to later frames.
- An ID collision is possible only when two processes draw the same 40 bits at the same moment. Then the merge treats the same ID as the same record, and the local side keeps its version, so the other thread is lost. The probability is negligible, so no detection or repair is provided.
- A failed merge saves only this process's state, which can overwrite other processes' changes. This happens only when the file is unparseable.
- If the lock file cannot be opened (for example, a read-only directory), saving is not deferred. It is an error.
