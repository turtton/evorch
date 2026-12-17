-- apply_migrations supplies the transaction and user_version guard.
-- The record of how a conversation root began, written before the run is published, in the
-- transaction that accepts its first input. `run_id` is the new root run of `thread_id`;
-- `intake_generation` is the intake generation (text form) when the root was started as a
-- Discord intake conversation and NULL for an ordinary conversation. It says how the root began.
-- It is not proof that the run was published, that it is the thread's current root, that it
-- finished, or that it holds any authority.
CREATE TABLE thread_root_starts (
 run_id TEXT PRIMARY KEY,
 thread_id TEXT NOT NULL,
 intake_generation TEXT,
 created_at_ns INTEGER NOT NULL
);
CREATE INDEX thread_root_starts_thread ON thread_root_starts(thread_id);
CREATE TRIGGER fence_thread_root_starts_insert BEFORE INSERT ON thread_root_starts
WHEN NEW.thread_id IN (SELECT thread_id FROM thread_tombstones)
  OR NEW.run_id IN (SELECT run_id FROM run_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_thread_root_starts_update BEFORE UPDATE ON thread_root_starts
WHEN NEW.thread_id IN (SELECT thread_id FROM thread_tombstones)
  OR NEW.run_id IN (SELECT run_id FROM run_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
