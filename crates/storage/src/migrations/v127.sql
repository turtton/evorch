-- Cloud dispatch journal (ADR 0056 §10, U2 B-D1): one row per remote tool call, written before
-- its call frame is sent. Written once and kept: no UPDATE, no DELETE, no REPLACE. No FKs.
CREATE TABLE cloud_dispatches (
 record_id TEXT PRIMARY KEY NOT NULL CHECK (length(record_id)=36),
 run_id TEXT NOT NULL CHECK (length(run_id) BETWEEN 1 AND 256),
 interruption TEXT NOT NULL CHECK (length(interruption) BETWEEN 1 AND 256),
 call_id TEXT NOT NULL CHECK (length(call_id) BETWEEN 1 AND 256),
 parent_call_id TEXT CHECK (parent_call_id IS NULL OR length(parent_call_id) BETWEEN 1 AND 256),
 tool TEXT NOT NULL CHECK (length(tool) BETWEEN 1 AND 256),
 env_id TEXT NOT NULL CHECK (length(env_id) BETWEEN 1 AND 1024),
 incarnation INTEGER NOT NULL CHECK (typeof(incarnation)='integer' AND incarnation >= 0),
 recorded_at_ns INTEGER NOT NULL,
 UNIQUE (run_id, interruption, call_id)
) WITHOUT ROWID;
CREATE TRIGGER cloud_dispatches_admit BEFORE INSERT ON cloud_dispatches
WHEN EXISTS(SELECT 1 FROM cloud_dispatches d WHERE d.record_id = NEW.record_id
  OR (d.run_id = NEW.run_id AND d.interruption = NEW.interruption AND d.call_id = NEW.call_id))
BEGIN SELECT RAISE(ABORT,'cloud dispatch records are never replaced'); END;
CREATE TRIGGER cloud_dispatches_immutable BEFORE UPDATE ON cloud_dispatches
BEGIN SELECT RAISE(ABORT,'cloud dispatch records are immutable'); END;
CREATE TRIGGER cloud_dispatches_kept BEFORE DELETE ON cloud_dispatches
BEGIN SELECT RAISE(ABORT,'cloud dispatch records are kept'); END;
