-- Cloud lane persistence (ADR 0056, U3b-2). WITHOUT ROWID: no rowid alias exists.
-- Every row is written once and kept: no UPDATE, no DELETE, no REPLACE. No foreign
-- keys: the rows outlive their lane, thread and close history.
CREATE TABLE cloud_restores (
 epoch INTEGER PRIMARY KEY CHECK (typeof(epoch)='integer' AND epoch > 0),
 at_ns INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE cloud_incarnations (
 thread_id TEXT NOT NULL,
 incarnation INTEGER NOT NULL
   CHECK (typeof(incarnation)='integer' AND incarnation BETWEEN 1 AND 4294967295),
 provider TEXT NOT NULL,
 env_name TEXT NOT NULL CHECK (length(env_name) BETWEEN 1 AND 63
   AND env_name GLOB '[a-z]*' AND env_name NOT GLOB '*[^a-z0-9-]*'),
 epoch INTEGER NOT NULL CHECK (typeof(epoch)='integer' AND epoch > 0),
 created_at_ns INTEGER NOT NULL,
 PRIMARY KEY (thread_id, incarnation),
 UNIQUE (provider, env_name)
) WITHOUT ROWID;
CREATE TABLE cloud_start_ops (
 op_id INTEGER PRIMARY KEY CHECK (typeof(op_id)='integer' AND op_id > 0),
 thread_id TEXT NOT NULL,
 incarnation INTEGER NOT NULL
   CHECK (typeof(incarnation)='integer' AND incarnation BETWEEN 1 AND 4294967295),
 kind TEXT NOT NULL,
 provider TEXT NOT NULL,
 env_name TEXT NOT NULL,
 project_key TEXT NOT NULL,
 epoch INTEGER NOT NULL CHECK (typeof(epoch)='integer' AND epoch > 0),
 recorded_at_ns INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE cloud_start_outcomes (
 op_id INTEGER NOT NULL CHECK (typeof(op_id)='integer' AND op_id > 0),
 outcome TEXT NOT NULL CHECK (outcome IN ('unknown','effect','noop')),
 at_ns INTEGER NOT NULL,
 PRIMARY KEY (op_id, outcome)
) WITHOUT ROWID;
CREATE TABLE cloud_waivers (
 waiver_id INTEGER PRIMARY KEY CHECK (typeof(waiver_id)='integer' AND waiver_id > 0),
 op_id INTEGER NOT NULL CHECK (typeof(op_id)='integer' AND op_id > 0),
 form TEXT NOT NULL CHECK (form IN ('start','row')),
 thread_id TEXT,
 incarnation INTEGER CHECK (incarnation IS NULL OR
   (typeof(incarnation)='integer' AND incarnation BETWEEN 1 AND 4294967295)),
 kind TEXT,
 actor TEXT NOT NULL CHECK (actor = 'human'),
 surface TEXT NOT NULL CHECK (surface IN ('desktop','web','cli')),
 client_id TEXT NOT NULL CHECK (length(client_id) BETWEEN 1 AND 256),
 at_ns INTEGER NOT NULL,
 CHECK ((form = 'start') = (thread_id IS NOT NULL AND incarnation IS NOT NULL AND kind IS NOT NULL)),
 CHECK ((form = 'row') = (thread_id IS NULL AND incarnation IS NULL AND kind IS NULL))
) WITHOUT ROWID;
CREATE TRIGGER cloud_restores_immutable BEFORE UPDATE ON cloud_restores
BEGIN SELECT RAISE(ABORT,'cloud restore records are immutable'); END;
CREATE TRIGGER cloud_restores_kept BEFORE DELETE ON cloud_restores
BEGIN SELECT RAISE(ABORT,'cloud restore records are kept'); END;
CREATE TRIGGER cloud_incarnations_immutable BEFORE UPDATE ON cloud_incarnations
BEGIN SELECT RAISE(ABORT,'cloud incarnation records are immutable'); END;
CREATE TRIGGER cloud_incarnations_kept BEFORE DELETE ON cloud_incarnations
BEGIN SELECT RAISE(ABORT,'cloud incarnation records are kept'); END;
CREATE TRIGGER cloud_start_ops_immutable BEFORE UPDATE ON cloud_start_ops
BEGIN SELECT RAISE(ABORT,'cloud start records are immutable'); END;
CREATE TRIGGER cloud_start_ops_kept BEFORE DELETE ON cloud_start_ops
BEGIN SELECT RAISE(ABORT,'cloud start records are kept'); END;
CREATE TRIGGER cloud_start_outcomes_immutable BEFORE UPDATE ON cloud_start_outcomes
BEGIN SELECT RAISE(ABORT,'cloud start outcomes are immutable'); END;
CREATE TRIGGER cloud_start_outcomes_kept BEFORE DELETE ON cloud_start_outcomes
BEGIN SELECT RAISE(ABORT,'cloud start outcomes are kept'); END;
CREATE TRIGGER cloud_waivers_immutable BEFORE UPDATE ON cloud_waivers
BEGIN SELECT RAISE(ABORT,'cloud waiver records are immutable'); END;
CREATE TRIGGER cloud_waivers_kept BEFORE DELETE ON cloud_waivers
BEGIN SELECT RAISE(ABORT,'cloud waiver records are kept'); END;
-- INSERT OR REPLACE deletes a conflicting row without firing the DELETE trigger
-- (recursive_triggers is off), so every conflict is refused before the insert.
CREATE TRIGGER cloud_restores_admit BEFORE INSERT ON cloud_restores
WHEN NEW.epoch IS NOT COALESCE((SELECT MAX(epoch) FROM cloud_restores),0)+1
  OR EXISTS(SELECT 1 FROM cloud_restores t WHERE t.epoch = NEW.epoch)
BEGIN SELECT RAISE(ABORT,'cloud restore epochs are consecutive and never replaced'); END;
CREATE TRIGGER cloud_incarnations_admit BEFORE INSERT ON cloud_incarnations
WHEN NOT EXISTS(SELECT 1 FROM cloud_environments b
       WHERE b.thread_id = NEW.thread_id AND b.provider = NEW.provider
         AND b.destroy_requested_at_ns IS NULL)
  OR NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
  OR NEW.incarnation IS NOT COALESCE((SELECT MAX(incarnation) FROM cloud_incarnations
       WHERE thread_id = NEW.thread_id),0)+1
  OR EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.thread_id = NEW.thread_id AND i.incarnation = NEW.incarnation)
  OR EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.provider = NEW.provider AND i.env_name = NEW.env_name)
BEGIN SELECT RAISE(ABORT,'cloud incarnation refused'); END;
-- The close fence: no start is recorded once the destroy of the binding is requested.
CREATE TRIGGER cloud_start_ops_admit BEFORE INSERT ON cloud_start_ops
WHEN EXISTS(SELECT 1 FROM cloud_start_ops t WHERE t.op_id = NEW.op_id)
  OR NOT EXISTS(SELECT 1 FROM cloud_environments b
       WHERE b.thread_id = NEW.thread_id AND b.provider = NEW.provider
         AND b.project_key = NEW.project_key AND b.destroy_requested_at_ns IS NULL)
  OR NOT EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.thread_id = NEW.thread_id AND i.incarnation = NEW.incarnation
         AND i.provider = NEW.provider AND i.env_name = NEW.env_name)
  OR NEW.incarnation IS NOT (SELECT MAX(incarnation) FROM cloud_incarnations
       WHERE thread_id = NEW.thread_id)
  OR NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
BEGIN SELECT RAISE(ABORT,'cloud start refused'); END;
CREATE TRIGGER cloud_start_outcomes_admit BEFORE INSERT ON cloud_start_outcomes
WHEN NOT EXISTS(SELECT 1 FROM cloud_start_ops s WHERE s.op_id = NEW.op_id)
  OR EXISTS(SELECT 1 FROM cloud_start_outcomes o
       WHERE o.op_id = NEW.op_id
         AND (o.outcome = NEW.outcome OR o.outcome IN ('effect','noop')))
BEGIN SELECT RAISE(ABORT,'cloud start outcome refused'); END;
CREATE TRIGGER cloud_waivers_admit BEFORE INSERT ON cloud_waivers
WHEN EXISTS(SELECT 1 FROM cloud_waivers w WHERE w.waiver_id = NEW.waiver_id)
  OR NOT EXISTS(SELECT 1 FROM cloud_start_ops s WHERE s.op_id = NEW.op_id)
BEGIN SELECT RAISE(ABORT,'cloud waiver refused'); END;
