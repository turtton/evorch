-- test-only reconstruction of the v119 schema (no lanes.detached_from_policy), not a production compatibility path.
ALTER TABLE lanes DROP COLUMN detached_from_policy;
