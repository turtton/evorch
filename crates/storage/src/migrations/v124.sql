-- Cloud environment ledger (ADR 0056): one row per lane thread bound to a cloud
-- environment. No foreign keys: the row outlives its lane, thread and close history.
CREATE TABLE cloud_environments (
 thread_id TEXT PRIMARY KEY NOT NULL,
 lane_id TEXT NOT NULL UNIQUE,
 provider TEXT NOT NULL,
 project_key TEXT NOT NULL,
 bound_at_ns INTEGER NOT NULL,
 destroy_requested_at_ns INTEGER,
 destroy_reason TEXT,
 destroy_close_id TEXT
) WITHOUT ROWID;
-- INSERT OR REPLACE deletes a conflicting row without firing the DELETE trigger
-- (recursive_triggers is off), so a conflict on either key is refused first.
CREATE TRIGGER cloud_environments_no_replace BEFORE INSERT ON cloud_environments
WHEN EXISTS(SELECT 1 FROM cloud_environments t
            WHERE t.thread_id = NEW.thread_id OR t.lane_id = NEW.lane_id)
BEGIN SELECT RAISE(ABORT,'cloud environment records are never replaced'); END;
CREATE TRIGGER cloud_environments_binding_immutable
BEFORE UPDATE OF thread_id, lane_id, provider, project_key, bound_at_ns ON cloud_environments
BEGIN SELECT RAISE(ABORT,'cloud binding is immutable'); END;
CREATE TRIGGER cloud_environments_destroy_request_kept
BEFORE UPDATE OF destroy_requested_at_ns, destroy_reason, destroy_close_id ON cloud_environments
WHEN OLD.destroy_requested_at_ns IS NOT NULL
BEGIN SELECT RAISE(ABORT,'a destroy request is never cleared or replaced'); END;
CREATE TRIGGER cloud_environments_kept BEFORE DELETE ON cloud_environments
BEGIN SELECT RAISE(ABORT,'cloud environment records are kept'); END;
