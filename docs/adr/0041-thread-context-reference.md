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

## Phase A (implemented)

The Phase A design (storage, runtime and GUI, sections A-1 to A-4) is implemented and is no longer recorded here. The code and migrations carry it.

## Phase B design

Phase B adds full-text search over bodies to `thread_search`. The plan was made after Phase A was merged (commit `5d23cab4`, PR #351). The original plan review items M1 to M6 and the follow-up review items R1 to R5 and S1 to S2 are reflected in the contracts below. This section is the authoritative Phase B record.

### Confirmed decisions

1. **B-1 default kinds.** The default `kinds` of `thread_search` are the existing metadata kinds (title, user, working note, final report) plus `conversation` (user and assistant text). `tool_use` and `tool_result` are searched only when named explicitly.
2. **B-2 capacity limit.** `[storage.thread_index] max_bytes` is provisionally 512 MiB. For 256 MiB, 512 MiB, and 1 GiB, the ADR records the kept runs (N of total), the oldest kept time, pending counts, and oversized counts. If 512 MiB were clearly wrong, it would be reported before merge. It is not clearly wrong (see the Phase 0 section).
3. **B-3 evicted items.** Raising the limit does not rebuild evicted indexes automatically. Only `reindex-threads --include-evicted` does. A new limit takes effect when the writer loads the setting.
4. **B-4 "old".** Measured by run creation time. Ties are broken by run ID in lexicographic order.

### Labels cited by code

The detailed Phase B contracts are implemented and are no longer recorded here. The labels below are still cited by code, tests and migrations, and keep their meaning:

- M1 extraction contract; M2 job; M3 schema v25 and atomic writes; M4 limits and capacity; M5 runtime search; M6 CLI and ownership.
- R1 provenance saving and updating; R2 state transitions and commit guards; R3 physical reserve and admission; R4 comparison representation and locators; R5 request contract and owner table.
- Ordered step 1 fixes the storage types, errors and fixtures (see the order below).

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
