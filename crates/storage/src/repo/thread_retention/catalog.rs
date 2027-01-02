//! Every table has a retention treatment. A test compares this list with the
//! schema, so a new table cannot be added without deciding what deleting an
//! archived thread does to it.

/// What a confirmed deletion does to a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Treatment {
    /// Deleted by the confirming transaction itself.
    ConfirmDelete,
    /// Deleted by bounded reclaim steps, found by run.
    ReclaimRun,
    /// Deleted by bounded reclaim steps, found by thread.
    ReclaimThread,
    /// Deleted by bounded reclaim steps, found by task.
    ReclaimTask,
    /// Deleted by the content blob collector once no reference table names the row.
    GcUnreferenced,
    /// A content blob reference table: follows its owner row through `ON DELETE
    /// CASCADE`, and its AFTER DELETE trigger queues the blob for the collector.
    CascadeOwner,
    /// Kept on purpose; the reason is the second field of the catalog entry.
    Keep,
    /// The tombstones themselves.
    Tombstone,
}

use Treatment::{
    CascadeOwner, ConfirmDelete, GcUnreferenced, Keep, ReclaimRun, ReclaimTask, ReclaimThread,
    Tombstone,
};

/// `(table, treatment, why)`. The memory full-text shadow tables and `sqlite_*` are excluded by the test.
pub(crate) const CATALOG: &[(&str, Treatment, &str)] = &[
    (
        "restart_transactions",
        Keep,
        "durable restart and permanent invalidation evidence",
    ),
    (
        "restart_expected_members",
        Keep,
        "partial capture and lane fallback exclusion tombstones",
    ),
    ("restart_components", Keep, "durable component dispositions"),
    (
        "restart_excluded_members",
        Keep,
        "clean stop lane fallback exclusion",
    ),
    (
        "restart_learning_inventory",
        Keep,
        "restart learning ownership evidence",
    ),
    (
        "restart_learning_members",
        Keep,
        "learning recovery disposition receipts",
    ),
    (
        "restart_run_tools",
        Keep,
        "one-request tool boundary evidence",
    ),
    (
        "restart_owner_progress",
        Keep,
        "cross-database owner cleanup readback progress",
    ),
    (
        "threads",
        ConfirmDelete,
        "removed when the family is confirmed; includes the archive/pin mirror columns \
         and their unnumbered-writer markers",
    ),
    (
        "thread_runs",
        ConfirmDelete,
        "removed when the family is confirmed",
    ),
    (
        "history_control",
        Keep,
        "projection versions and discovery position; no run data",
    ),
    (
        "history_message_sources",
        ReclaimRun,
        "events-only transcript projection",
    ),
    (
        "history_pending_parts",
        ReclaimRun,
        "events-only transcript projection",
    ),
    (
        "history_tool_starts",
        ReclaimRun,
        "events-only transcript projection",
    ),
    (
        "history_messages",
        ReclaimRun,
        "events-only transcript projection",
    ),
    (
        "history_event_cuts",
        ReclaimRun,
        "events-only transcript projection",
    ),
    (
        "history_run_state",
        ReclaimRun,
        "events-only transcript projection",
    ),
    ("events", ReclaimRun, "by run_id; unattributable rows stay"),
    (
        "run_messages",
        ReclaimRun,
        "one row per message; reclaimed before the header it points at",
    ),
    (
        "run_contexts",
        ReclaimRun,
        "run header: configuration and checkpoint list",
    ),
    (
        "run_context_provenance",
        ReclaimRun,
        "sidecar of the snapshot; its message rows are reclaimed first",
    ),
    (
        "run_message_provenance",
        ReclaimRun,
        "one provenance entry per row; reclaimed before the sidecar header it points at",
    ),
    ("run_ledger", ReclaimRun, "run notes, deleted with a grant"),
    (
        "recovery_members",
        ReclaimRun,
        "runtime recovery recipes, reclaimed by run",
    ),
    (
        "recovery_claim_members",
        ReclaimRun,
        "claim incarnation receipts, reclaimed by run",
    ),
    (
        "recovery_manifests",
        Keep,
        "component metadata; member erasure trigger removes the whole component",
    ),
    (
        "recovery_claims",
        Keep,
        "claim metadata; cascades with its erased recovery component",
    ),
    (
        "cli_continuity_grants",
        Keep,
        "durable CLI continuity evidence: token digests and fixed deadlines of a planned restart",
    ),
    (
        "cli_continuity_clock",
        Keep,
        "high-water mark of the time CLI continuity has observed",
    ),
    (
        "recovery_graph_control",
        Keep,
        "durable graph eligibility and revocation fences owned by restart recovery",
    ),
    (
        "recovery_graph_effects",
        Keep,
        "durable graph operation idempotence and readback receipts",
    ),
    (
        "recovery_graph_thread_progress",
        Keep,
        "owner-free graph scratch cleanup readback progress",
    ),
    (
        "recovery_graph_thread_progress_v1",
        Keep,
        "legacy owner-generation progress is diagnostic only, never reused as cleanup evidence",
    ),
    ("host_input_receipts", ReclaimRun, "delivery receipts"),
    (
        "thread_root_starts",
        ReclaimRun,
        "how the root began, recorded before it was published; the closure reaches its thread",
    ),
    (
        "resume_intents",
        ReclaimRun,
        "incarnation, safe-point receipt and durable input queue",
    ),
    (
        "host_chat_submissions",
        ReclaimRun,
        "fingerprints of accepted chat messages, kept with their run",
    ),
    ("review_evidence", ReclaimRun, "review evidence"),
    ("review_lineage_edges", ReclaimRun, "review lineage"),
    ("assistant_references", ReclaimRun, "approved references"),
    ("user_questions", ReclaimRun, "questions asked by the run"),
    ("user_question_links", ReclaimRun, "question recipients"),
    (
        "user_question_refs",
        ReclaimRun,
        "follows its question through ON DELETE CASCADE",
    ),
    (
        "user_question_supersessions",
        ReclaimRun,
        "follows its question through ON DELETE CASCADE",
    ),
    (
        "user_question_wake",
        ReclaimRun,
        "follows its question through ON DELETE CASCADE",
    ),
    ("conversation_blocks", ReclaimRun, "search index text"),
    ("thread_index_runs", ReclaimRun, "ends as a deleted row"),
    (
        "thread_start_untracked",
        ReclaimThread,
        "captured untracked files",
    ),
    ("thread_start_states", ReclaimThread, "captured start state"),
    (
        "lanes",
        ReclaimThread,
        "the lane of a deleted thread; deleted after its reports, which cascade to its keys",
    ),
    (
        "lane_reports",
        ReclaimThread,
        "report history of a deleted lane thread",
    ),
    (
        "lane_delivery_keys",
        ReclaimThread,
        "follows its lane row through ON DELETE CASCADE",
    ),
    (
        "lane_question_routes",
        ReclaimThread,
        "requester/responder thread; also cascades with question/lane",
    ),
    (
        "lane_notifications",
        ReclaimThread,
        "source/destination thread, before receipts can disappear",
    ),
    (
        "lane_delivery_destinations",
        ReclaimThread,
        "destination thread control and lease",
    ),
    (
        "reminders",
        ReclaimThread,
        "scheduled tasks belong to the deleted thread",
    ),
    (
        "discord_notices",
        ReclaimThread,
        "opaque notice IDs of the deleted intake thread",
    ),
    (
        "discord_scan_state",
        ReclaimThread,
        "scan position of the deleted intake thread",
    ),
    (
        "discord_threads",
        ReclaimThread,
        "public threads and subscriptions of the deleted intake thread",
    ),
    (
        "discord_intake_attention",
        ReclaimThread,
        "unattended-batch count of the deleted intake thread",
    ),
    (
        "discord_reply_attempts",
        Keep,
        "send budget and one-reply-per-message evidence of a bot in a channel; a deleted or re-registered intake thread must not reset it",
    ),
    (
        "discord_reply_pause",
        Keep,
        "a stop that only the owner lifts; it names a bot and a channel, never a thread",
    ),
    (
        "discord_delete_attempts",
        Keep,
        "deletion budget and one-deletion-per-message evidence of a bot in a parent channel; a deleted or re-registered intake thread must not reset it",
    ),
    (
        "discord_delete_pause",
        Keep,
        "a stop that only the owner lifts; it names a bot and a parent channel, never a thread",
    ),
    (
        "discord_role_attempts",
        Keep,
        "role-change budget and one-request-per-member-and-role evidence of a bot in a guild; a deleted or re-registered intake thread must not reset it",
    ),
    (
        "discord_role_attempt_channels",
        Keep,
        "the parent channels a role-change attempt holds back notices in; it names no thread",
    ),
    (
        "discord_role_quiet",
        Keep,
        "the periods a person was kept quiet by a role change, per parent channel; it names no thread and must not be reset by one",
    ),
    (
        "discord_role_pause",
        Keep,
        "a stop that only the owner lifts; it names a bot and a guild, never a thread",
    ),
    (
        "discord_candidate_routes",
        Keep,
        "the owner's choice of lead and its revision for an intake; how long candidate rows live is not decided yet (ADR 0049 §7.8), so a deleted intake thread leaves them",
    ),
    (
        "discord_candidates",
        Keep,
        "candidates of an intake and what the lead recorded; their retention is not decided yet (ADR 0049 §7.8)",
    ),
    (
        "discord_candidate_posts",
        Keep,
        "opaque Discord IDs of a live candidate, no text; removed when the candidate is retired, otherwise kept with it (ADR 0049 §7.8)",
    ),
    (
        "discord_candidate_receipts",
        Keep,
        "the lead run that took a candidate; kept with the candidate (ADR 0049 §7.8)",
    ),
    (
        "discord_candidate_outcomes",
        Keep,
        "the words a lead recorded and whether the intake took them; kept with the candidate (ADR 0049 §7.8)",
    ),
    (
        "discord_candidate_budget",
        Keep,
        "the unattended room of leads in a project; a deleted thread must not reset it",
    ),
    (
        "discord_candidate_sources",
        Keep,
        "where the intake was shown the candidate's message (a call, a position, an opaque reference), no text; removed when the candidate is retired, otherwise kept with it (ADR 0049 §7.8)",
    ),
    ("lane_state", Keep, "ledger/topology revision singleton"),
    (
        "lane_handoff_questions",
        ReclaimRun,
        "follows its question through ON DELETE CASCADE; ownership does not return to a later source incarnation",
    ),
    (
        "lane_handoffs",
        ReclaimThread,
        "retained while source or target survives; source tombstone and target lane delete triggers collect it only after both are gone",
    ),
    (
        "lane_management_receipts",
        ReclaimThread,
        "bounded management operation receipts of the deleted lane",
    ),
    (
        "lane_instructions",
        ReclaimThread,
        "immutable lead instruction texts of the deleted lane; a deleted lead thread does not take them",
    ),
    (
        "lane_instruction_receipts",
        ReclaimThread,
        "bounded instruction operation receipts of the deleted lane",
    ),
    (
        "lane_instruction_withdrawals",
        ReclaimThread,
        "withdrawal records of the deleted lane; a deleted lead thread does not take them",
    ),
    (
        "pr_auto_fix_state",
        Keep,
        "PR-wide budget, policy and source guard survive thread deletion",
    ),
    (
        "pr_notices",
        Keep,
        "PR/SHA dedup survives deletion; tombstone trigger clears thread references and payload",
    ),
    (
        "pr_auto_fix_limit_events",
        Keep,
        "one exhaustion event per PR budget epoch",
    ),
    ("lane_stall_episodes", ReclaimThread, "lane episode history"),
    (
        "lane_recovery_episodes",
        ReclaimThread,
        "destination/root tombstone triggers reclaim recovery history",
    ),
    (
        "lane_verifications",
        ReclaimThread,
        "lane verification evidence and reviewer binding",
    ),
    ("lane_closes", ReclaimThread, "immutable lane close history"),
    (
        "cloud_environments",
        Keep,
        "binding and destroy request of a cloud environment, which outlives its lane (ADR 0056)",
    ),
    (
        "cloud_restores",
        Keep,
        "one row per core start; its epoch orders every other cloud record",
    ),
    (
        "cloud_incarnations",
        Keep,
        "environment generations and their names, which outlive the lane",
    ),
    (
        "cloud_start_ops",
        Keep,
        "starts recorded before they were sent; an unanswered one may still hold an environment",
    ),
    (
        "cloud_start_outcomes",
        Keep,
        "what became of each start; without it a start counts again",
    ),
    (
        "cloud_waivers",
        Keep,
        "waivers a human gave, with who gave them",
    ),
    (
        "cloud_destroy_ops",
        Keep,
        "destroys recorded before they were sent; without one an environment reads as live",
    ),
    (
        "cloud_destroy_outcomes",
        Keep,
        "what became of each destroy; only a confirmed one says the environment is gone",
    ),
    (
        "cloud_env_ends",
        Keep,
        "where a lane stopped owning an environment, which outlives the lane",
    ),
    (
        "cloud_env_uses",
        Keep,
        "last use and saved hold of each environment, which an idle destroy is decided from",
    ),
    (
        "cloud_dispatches",
        Keep,
        "remote tool calls recorded before they were sent; the record outlives its run and is never proven unsent by its absence (ADR 0056 §10)",
    ),
    (
        "federation_state",
        Keep,
        "the cluster instance id; peers fence every request on it",
    ),
    (
        "federation_peers",
        Keep,
        "registered peers; the proxy lead is never a thread, so no thread deletion reaches it",
    ),
    (
        "federation_lanes",
        Keep,
        "relationship and terminal position of a federated lane; the peer reads it after the lane is gone",
    ),
    (
        "federation_journal",
        Keep,
        "append-only notices a peer has not necessarily fetched; S2a has no pruning (ADR 0050)",
    ),
    (
        "federation_ops",
        Keep,
        "stored results a peer replays on retry; S2a has no pruning (ADR 0050)",
    ),
    (
        "federation_link_identity",
        Keep,
        "this core's name toward every cluster; a cluster knows its peer by it",
    ),
    (
        "federation_bindings",
        Keep,
        "the position accepted in a cluster's journal; losing it would re-read or skip notices",
    ),
    (
        "federated_lanes",
        Keep,
        "lanes running on a cluster outlive the lead thread that opened them; their notices to a deleted lead are dropped at acceptance",
    ),
    (
        "federation_outbound",
        Keep,
        "operations not yet answered by the cluster and the answers kept for retries",
    ),
    (
        "federation_notices",
        Keep,
        "accepted notices are the dedupe keys of the cluster's append-only journal; S2a has no pruning (ADR 0050)",
    ),
    (
        "federated_questions",
        Keep,
        "unanswered lead questions of cluster lanes, replaced by each status read",
    ),
    (
        "archive_blocker_cleanup_receipts",
        Keep,
        "one-time offline cleanup completion evidence: hashes and counts only, no thread body",
    ),
    (
        "lane_forward_receipts",
        ReclaimThread,
        "atomic question forward receipts",
    ),
    (
        "thread_pull_requests",
        ReclaimThread,
        "links and their unlink history of a deleted thread",
    ),
    (
        "thread_pull_request_candidates",
        ReclaimThread,
        "candidates suggested for a deleted thread",
    ),
    (
        "thread_pull_request_inheritance",
        ReclaimThread,
        "the inheritance row of a deleted child thread; a parent's deletion leaves its \
         children's rows alone",
    ),
    (
        "thread_pull_request_state",
        ReclaimThread,
        "lifecycle revision, notification keys and local HEAD of a deleted thread",
    ),
    (
        "conversation_plans",
        ReclaimThread,
        "the plan of a deleted thread; the last row of its reclaim, after its nodes and history",
    ),
    (
        "conversation_plan_nodes",
        ReclaimThread,
        "found through the plan of the deleted thread, in bounded batches",
    ),
    (
        "conversation_plan_history",
        ReclaimThread,
        "found through the plan of the deleted thread, in bounded batches",
    ),
    (
        "conversation_plan_links",
        ReclaimThread,
        "found through the plan of the deleted thread, in bounded batches",
    ),
    (
        "pull_request_snapshots",
        Keep,
        "shared by pull request, not by thread: the facts of a key no thread references are \
         cleared when its last thread is reclaimed, but the row stays as a tiny sequence \
         counter so a fetch started before the clearing can never outrank a later one",
    ),
    (
        "lane_list_snapshots",
        Keep,
        "bounded by count (newest per lead and overall); rows of deleted lanes are skipped on read",
    ),
    (
        "lane_list_snapshot_rows",
        Keep,
        "follows its snapshot through ON DELETE CASCADE",
    ),
    ("tasks", ReclaimTask, "tasks of the family's runs"),
    ("task_links", ReclaimTask, "links of those tasks"),
    (
        "task_queue_ledger",
        ReclaimTask,
        "deleted with a grant, found by JSON payload",
    ),
    (
        "content_blobs",
        GcUnreferenced,
        "collected once no content_blob_refs_* table names the blob",
    ),
    (
        "content_blob_refs_event",
        CascadeOwner,
        "follows its event row; the trigger queues the blob",
    ),
    (
        "content_blob_refs_header",
        CascadeOwner,
        "follows its run header; the trigger queues the blob",
    ),
    (
        "content_blob_refs_message",
        CascadeOwner,
        "follows its message row; the trigger queues the blob",
    ),
    (
        "content_blob_gc_queue",
        Keep,
        "resumable collector work list; the collector empties it",
    ),
    ("usage_requests", Keep, "cost accounting is kept"),
    ("usage_daily", Keep, "cost accounting is kept"),
    ("usage_run_threads", Keep, "cost attribution is kept"),
    ("learning_claims", Keep, "learning is kept"),
    ("learning_claim_roots", Keep, "learning is kept"),
    (
        "learning_progress",
        Keep,
        "message hashes and positions only, no content; learning is kept",
    ),
    (
        "learning_progress_runs",
        Keep,
        "message hashes and positions only, no content; learning is kept",
    ),
    (
        "learning_progress_messages",
        Keep,
        "message hashes and positions only, no content; learning is kept",
    ),
    (
        "learning_jobs",
        Keep,
        "bounded job diagnostics outlive evidence",
    ),
    (
        "learning_job_staging",
        Keep,
        "private extraction is deleted on interrupt or terminal commit",
    ),
    (
        "learning_job_publications",
        Keep,
        "job publication is exactly once",
    ),
    (
        "learning_attempt_receipts",
        Keep,
        "hashed CAS receipts resolve unknown ACKs without replay",
    ),
    (
        "learning_job_evidence",
        Keep,
        "live evidence is deleted in the transaction that ends its job",
    ),
    ("improvement_candidates", Keep, "learning is kept"),
    ("improvement_intake", Keep, "learning is kept"),
    (
        "improvement_file_proposals",
        Keep,
        "reviewed proposals and their apply receipts outlive threads; a file edit is confirmed by a person later",
    ),
    (
        "issue_submissions",
        Keep,
        "send fences and receipts outlive candidates and threads",
    ),
    (
        "issue_submission_drafts",
        Keep,
        "scope-bound report refs outlive their bounded previews and threads",
    ),
    (
        "issue_submission_resolutions",
        Keep,
        "human resolution audit outlives send attempts and threads",
    ),
    (
        "improvement_observations",
        Keep,
        "cross-owner replay receipts outlive threads and candidate retention",
    ),
    ("memory_ledger", Keep, "learning is kept"),
    ("memory_entries", Keep, "learning is kept"),
    ("memory_fts", Keep, "learning is kept"),
    ("thread_index_requests", Keep, "request history"),
    (
        "thread_index_request_targets",
        Keep,
        "request history; pending targets close as gaps",
    ),
    ("thread_index_state", Keep, "index job singleton"),
    ("thread_index_lease", Keep, "index job singleton"),
    (
        "eval_samples",
        Keep,
        "an evaluation sample is never confirmed for deletion",
    ),
    ("sessions", Keep, "session totals follow event deletion"),
    (
        "event_session_bytes",
        Keep,
        "accounting follows event deletion",
    ),
    ("event_day_bytes", Keep, "accounting follows event deletion"),
    ("downsampled_metrics", Keep, "metrics"),
    ("catalog_updates", Keep, "catalog history"),
    ("messages", Keep, "legacy table"),
    ("agent_runs", Keep, "legacy table"),
    ("retention_identity", Keep, "retention bookkeeping"),
    ("retention_binding", Keep, "retention bookkeeping"),
    (
        "accepted_admin_operations",
        Keep,
        "the administrative audit is bounded by its own count, size and age limits",
    ),
    (
        "admin_denials",
        Keep,
        "aggregated refusals are bounded by their own count, size and age limits",
    ),
    ("retention_staging_state", Keep, "retention bookkeeping"),
    ("retention_staging", Keep, "retention bookkeeping"),
    ("retention_unresolved", Keep, "retention bookkeeping"),
    ("reclaim_jobs", Keep, "retention bookkeeping"),
    ("reclaim_oversized", Keep, "retention bookkeeping"),
    ("run_ledger_delete_grants", Keep, "retention bookkeeping"),
    ("task_queue_delete_grants", Keep, "retention bookkeeping"),
    ("artifact_refs", Keep, "artifact collector input"),
    ("gc_state", Keep, "artifact collector state"),
    ("gc_unknown_meta", Keep, "artifact collector state"),
    ("thread_tombstones", Tombstone, "the fence"),
    (
        "thread_goal_usage_current",
        Keep,
        "goals move across thread/root boundaries; retain only goal_id and cumulative counters",
    ),
    ("run_tombstones", Tombstone, "the fence"),
    ("task_tombstones", Tombstone, "the fence"),
    (
        "github_intake_state",
        Keep,
        "issued GitHub intake counters; a deleted intake thread must not reset a generation",
    ),
    (
        "github_binding_state",
        Keep,
        "binding identity and generation, not thread content; kept when its intake thread is deleted",
    ),
    (
        "github_poll_state",
        Keep,
        "round token and rotation of a binding; a deleted or re-registered intake thread must not reset them",
    ),
    (
        "github_scan_state",
        Keep,
        "read positions of a binding's repositories, not thread content",
    ),
    (
        "github_notices",
        ReclaimThread,
        "item numbers and author logins waiting for the deleted intake thread",
    ),
    (
        "github_wake_slots",
        Keep,
        "wake budget of a binding; deleting an intake thread must not reset it",
    ),
    (
        "github_candidate_routes",
        Keep,
        "the lead of a binding and the revision it was set under; a deleted intake thread must not reset it",
    ),
    (
        "github_candidates",
        ReclaimThread,
        "candidates of the deleted intake thread: item numbers, author logins and a waiting summary",
    ),
    (
        "github_candidate_receipts",
        Keep,
        "which lead run took a candidate; its history stays marked however the intake ends",
    ),
    (
        "github_candidate_budget",
        Keep,
        "the unattended room of a binding's lead; deleting an intake thread must not reset it",
    ),
    (
        "github_intake_inbox",
        ReclaimThread,
        "replies and route facts waiting for the deleted intake thread, including a redacted instruction",
    ),
    (
        "github_comment_attempts",
        Keep,
        "comment budget and the never-resend evidence across all bindings, not thread content; deleting an intake thread or removing a binding must not reset it",
    ),
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::CATALOG;
    use crate::Database;

    #[test]
    fn every_table_has_a_retention_treatment() {
        // Given: the latest schema.
        let database = Database::open_in_memory().unwrap();
        let mut statement = database
            .conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                 AND name NOT GLOB 'memory_fts_*'",
            )
            .unwrap();
        let tables: BTreeSet<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        // Then: the catalog lists exactly those tables, once each.
        let catalogued: BTreeSet<String> = CATALOG
            .iter()
            .map(|(name, ..)| (*name).to_owned())
            .collect();
        assert_eq!(catalogued.len(), CATALOG.len(), "a table is listed twice");
        assert_eq!(catalogued, tables);
    }

    #[test]
    fn content_blob_reference_tables_cascade_with_their_owner() {
        // Given: the latest schema and the catalog.
        let database = Database::open_in_memory().unwrap();
        let tables = crate::repo::content_blobs::ref_tables(&database.conn).unwrap();

        // Then: every reference table in the schema is catalogued as following its
        // owner, and no other entry claims that treatment, so the collector's table
        // discovery and the catalog cannot drift apart.
        let cascading: Vec<&str> = CATALOG
            .iter()
            .filter(|(_, treatment, _)| *treatment == super::Treatment::CascadeOwner)
            .map(|(name, ..)| *name)
            .collect();
        assert_eq!(cascading, tables);
        assert!(
            CATALOG
                .iter()
                .filter(|(name, ..)| name.starts_with(crate::body_store::REF_TABLE_PREFIX))
                .all(|(_, treatment, _)| *treatment == super::Treatment::CascadeOwner)
        );
    }
}
