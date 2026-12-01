-- Test-only reconstruction of v90; never a production downgrade.
ALTER TABLE pull_request_snapshots DROP COLUMN display_body;
