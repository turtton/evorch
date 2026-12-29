-- The size of a pull request's change (changed files, added and deleted lines), for display
-- only. Adopted with the facts of the same fetch (the same success_seq) but not one of them:
-- no review, manifest, notice or agent input reads it. All three are NULL when no fetch gave
-- all of them; there is no CHECK, so a value that cannot be read fails only itself.
ALTER TABLE pull_request_snapshots ADD COLUMN diff_changed_files INTEGER;
ALTER TABLE pull_request_snapshots ADD COLUMN diff_additions INTEGER;
ALTER TABLE pull_request_snapshots ADD COLUMN diff_deletions INTEGER;
