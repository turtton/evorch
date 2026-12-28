-- test-only reconstruction of the v125 schema (no cloud destroy or end records), not a production compatibility path.
DROP TRIGGER cloud_env_ends_admit;
DROP TRIGGER cloud_destroy_outcomes_admit;
DROP TRIGGER cloud_destroy_ops_admit;
DROP TRIGGER cloud_env_ends_kept;
DROP TRIGGER cloud_env_ends_immutable;
DROP TRIGGER cloud_destroy_outcomes_kept;
DROP TRIGGER cloud_destroy_outcomes_immutable;
DROP TRIGGER cloud_destroy_ops_kept;
DROP TRIGGER cloud_destroy_ops_immutable;
DROP INDEX cloud_destroy_ops_auto_once;
DROP TABLE cloud_env_ends;
DROP TABLE cloud_destroy_outcomes;
DROP TABLE cloud_destroy_ops;
