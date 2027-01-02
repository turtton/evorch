-- apply_migrations supplies the transaction and user_version guard.
-- GitHub comment ledger (unit C). The permit is recorded before gh starts and the result after
-- the child's end is confirmed, so a crash, a second caller or a retry cannot add a post. Opaque
-- IDs, a digest and states only: no body, author, title or URL. No build writes a row yet: the
-- GitHub intake is not enabled.
-- No column constraints: the writer validates what it writes and readers decode per column, so
-- the repair of a damaged row cannot fail on the damage it repairs.
CREATE TABLE github_comment_attempts (
 attempt_id TEXT PRIMARY KEY,
 binding_key TEXT,
 generation INTEGER,
 config_revision INTEGER,
 repo TEXT,
 kind TEXT,
 number INTEGER,
 body_sha256 TEXT,
 state TEXT,
 core_epoch TEXT,
 started_at INTEGER,
 settled_at INTEGER
);
