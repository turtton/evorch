-- apply_migrations supplies the transaction and user_version guard.
-- Proposed edits to an instruction file (SKILL.md, AGENTS.md) and observations about one.
-- A row is created only by the publication of a reviewed learning job, so every row here
-- was approved by the independent reviewer; nothing in this table touches a file. A user
-- confirms a `file_edit` row, and only then does the host write the file.
CREATE TABLE improvement_file_proposals (
    proposal_id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    task_id TEXT NOT NULL,
    slot INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('file_edit', 'advisory')),
    scope TEXT NOT NULL CHECK(scope IN ('project', 'user')),
    target_kind TEXT NOT NULL CHECK(target_kind IN ('agents_md', 'skill')),
    target_key TEXT NOT NULL,
    target_label TEXT NOT NULL,
    target_path TEXT NOT NULL,
    base_hash TEXT NOT NULL,
    after_hash TEXT,
    edits_json TEXT NOT NULL,
    reason TEXT NOT NULL,
    evidence_json TEXT NOT NULL,
    review_rationale TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('pending', 'applying', 'applied', 'dismissed', 'stale')),
    digest TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1,
    apply_operation_id TEXT,
    created_at_ns INTEGER NOT NULL,
    updated_at_ns INTEGER NOT NULL,
    UNIQUE(task_id, slot),
    CHECK((kind = 'file_edit') = (after_hash IS NOT NULL))
);
CREATE INDEX idx_improvement_file_proposals_project
    ON improvement_file_proposals(project, created_at_ns DESC);
CREATE INDEX idx_improvement_file_proposals_target
    ON improvement_file_proposals(project, target_key, state);
