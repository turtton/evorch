-- Test fixture only: reproduce the v98 shape. Retired snapshots cannot be restored.
DROP TABLE issue_submission_resolutions;
ALTER TABLE issue_submission_drafts RENAME TO issue_submission_drafts_v99;
CREATE TABLE issue_submission_drafts (
    draft_ref TEXT NOT NULL PRIMARY KEY,
    principal_method TEXT NOT NULL,
    principal_subject TEXT NOT NULL,
    project_scope TEXT NOT NULL,
    producer TEXT NOT NULL,
    problem_key TEXT NOT NULL,
    digest TEXT NOT NULL,
    snapshot TEXT NOT NULL,
    attempted INTEGER NOT NULL DEFAULT 0 CHECK (attempted IN (0, 1))
) STRICT;
INSERT INTO issue_submission_drafts
    (rowid, draft_ref, principal_method, principal_subject, project_scope, producer, problem_key, digest, snapshot, attempted)
SELECT creation_order, draft_ref, principal_method, principal_subject, project_scope, producer, problem_key, digest, snapshot, attempted
FROM issue_submission_drafts_v99 WHERE snapshot IS NOT NULL;
DROP TABLE issue_submission_drafts_v99;
