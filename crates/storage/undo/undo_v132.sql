-- test-only reconstruction of the v131 schema (no GitHub polling state), not a production compatibility path.
DROP TRIGGER fence_github_notices_insert;
DROP TRIGGER fence_github_notices_update;
DROP INDEX github_notices_binding;
DROP INDEX github_notices_thread;
DROP INDEX github_wake_slots_claimed;
DROP TABLE github_wake_slots;
DROP TABLE github_notices;
DROP TABLE github_scan_state;
DROP TABLE github_poll_state;
