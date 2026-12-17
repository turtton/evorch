-- test-only reconstruction of the v118 schema (no thread_root_starts), not a production compatibility path.
DROP TRIGGER fence_thread_root_starts_update;
DROP TRIGGER fence_thread_root_starts_insert;
DROP INDEX thread_root_starts_thread;
DROP TABLE thread_root_starts;
