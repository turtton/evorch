-- Old snapshots have no creation time. Retire them, but keep their scope,
-- replay fence and insertion order. The send ledger is deliberately untouched.
ALTER TABLE issue_submission_drafts RENAME TO issue_submission_drafts_v98;
CREATE TABLE issue_submission_drafts (
    creation_order INTEGER PRIMARY KEY,
    draft_ref TEXT NOT NULL UNIQUE,
    principal_method TEXT NOT NULL,
    principal_subject TEXT NOT NULL,
    project_scope TEXT NOT NULL,
    producer TEXT NOT NULL,
    problem_key TEXT NOT NULL,
    digest TEXT,
    snapshot TEXT,
    created_at_ns INTEGER,
    attempted INTEGER NOT NULL DEFAULT 0 CHECK (attempted IN (0, 1)),
    CHECK ((snapshot IS NULL AND digest IS NULL AND created_at_ns IS NULL)
           OR (snapshot IS NOT NULL AND digest IS NOT NULL AND created_at_ns IS NOT NULL))
) STRICT;
INSERT INTO issue_submission_drafts
    (creation_order, draft_ref, principal_method, principal_subject, project_scope, producer, problem_key, attempted)
SELECT rowid, draft_ref, principal_method, principal_subject, project_scope, producer, problem_key, attempted
FROM issue_submission_drafts_v98;
DROP TABLE issue_submission_drafts_v98;
CREATE INDEX idx_issue_submission_previews ON issue_submission_drafts
    (producer, principal_method, principal_subject, project_scope, creation_order)
    WHERE snapshot IS NOT NULL;
CREATE INDEX idx_issue_submission_problem ON issue_submission_drafts (producer, problem_key);

CREATE TABLE issue_submission_resolutions (
    operation_id TEXT NOT NULL PRIMARY KEY,
    principal_method TEXT NOT NULL,
    principal_subject TEXT NOT NULL,
    project_scope TEXT NOT NULL,
    draft_ref TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (decision IN ('created', 'not_created')),
    repository TEXT,
    issue_number TEXT,
    issue_url TEXT,
    CHECK ((decision='created' AND repository IS NOT NULL AND issue_number IS NOT NULL AND issue_url IS NOT NULL)
           OR (decision='not_created' AND repository IS NULL AND issue_number IS NULL AND issue_url IS NULL))
) STRICT;
