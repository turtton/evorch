-- test-only reconstruction of the v128 schema (no pull request diff totals), not a production compatibility path.
ALTER TABLE pull_request_snapshots DROP COLUMN diff_changed_files;
ALTER TABLE pull_request_snapshots DROP COLUMN diff_additions;
ALTER TABLE pull_request_snapshots DROP COLUMN diff_deletions;
