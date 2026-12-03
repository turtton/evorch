-- What learning already took from a source root. Hashes and positions only, never message
-- content, so a Boundary (close or idle) can offer just what changed since the last pass.
CREATE TABLE learning_progress (
    source_root TEXT PRIMARY KEY NOT NULL,
    thread_id TEXT,
    revision INTEGER NOT NULL CHECK(revision >= 1)
);
CREATE TABLE learning_progress_runs (
    source_root TEXT NOT NULL,
    run_id TEXT NOT NULL,
    snapshot_revision INTEGER NOT NULL,
    message_count INTEGER NOT NULL,
    PRIMARY KEY(source_root, run_id)
) WITHOUT ROWID;
CREATE TABLE learning_progress_messages (
    source_root TEXT NOT NULL,
    run_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    msg_sha256 BLOB NOT NULL CHECK(length(msg_sha256) = 32),
    -- 1 when a job took the message, 0 when it was observed but left out.
    accepted INTEGER NOT NULL CHECK(accepted IN (0, 1)),
    PRIMARY KEY(source_root, run_id, ordinal)
) WITHOUT ROWID;
CREATE INDEX learning_progress_thread ON learning_progress(thread_id);
-- A Boundary claim only spends the daily quota and names its task. Progress, not a root
-- claim, keeps a Boundary from repeating itself, and it never blocks a Goal or a Done.
ALTER TABLE learning_claims ADD COLUMN is_boundary INTEGER NOT NULL DEFAULT 0;
