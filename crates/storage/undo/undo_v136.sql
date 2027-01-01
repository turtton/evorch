-- test-only reconstruction of the schema before the per-thread cloud ledger indexes, not a
-- production compatibility path.
DROP INDEX cloud_destroy_ops_env;
DROP INDEX cloud_destroy_ops_thread;
DROP INDEX cloud_destroy_ops_unattributed;
