-- Drafts are local previews scoped to the verified principal and project that
-- requested them; the globally shared send fence is not a candidate attribute.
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

CREATE TABLE issue_submissions (
    producer TEXT NOT NULL,
    problem_key TEXT NOT NULL,
    draft_ref TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    core_epoch TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('sending', 'not_sent', 'sent', 'unknown')),
    repository TEXT NOT NULL,
    issue_number TEXT,
    issue_url TEXT,
    failure TEXT,
    UNIQUE (producer, problem_key)
) STRICT;
