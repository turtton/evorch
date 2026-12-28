-- Cloud lane destroy and end records (ADR 0056, U3b-3a). WITHOUT ROWID: no rowid alias
-- exists. Every row is written once and kept: no UPDATE, no DELETE, no REPLACE. No foreign
-- keys: the rows outlive their lane, thread and close history. No product path writes them.

-- A destroy recorded before it is sent. `lane` names the incarnation of a lane; `orphan`
-- names an environment no lane ever had.
CREATE TABLE cloud_destroy_ops (
 op_id INTEGER PRIMARY KEY CHECK (typeof(op_id)='integer' AND op_id > 0),
 form TEXT NOT NULL CHECK (form IN ('lane','orphan')),
 provider TEXT NOT NULL,
 env_name TEXT NOT NULL CHECK (length(env_name) BETWEEN 1 AND 63
   AND env_name GLOB '[a-z]*' AND env_name NOT GLOB '*[^a-z0-9-]*'),
 thread_id TEXT,
 incarnation INTEGER CHECK (incarnation IS NULL OR
   (typeof(incarnation)='integer' AND incarnation BETWEEN 1 AND 4294967295)),
 origin TEXT NOT NULL CHECK (origin IN ('lane_close','human')),
 surface TEXT CHECK (surface IS NULL OR surface IN ('desktop','web','cli')),
 client_id TEXT CHECK (client_id IS NULL OR length(client_id) BETWEEN 1 AND 256),
 epoch INTEGER NOT NULL CHECK (typeof(epoch)='integer' AND epoch > 0),
 recorded_at_ns INTEGER NOT NULL,
 CHECK ((form='lane') = (thread_id IS NOT NULL AND incarnation IS NOT NULL)),
 CHECK ((origin='human') = (surface IS NOT NULL AND client_id IS NOT NULL)),
 CHECK ((form='orphan') = (thread_id IS NULL AND incarnation IS NULL)),
 CHECK ((origin='lane_close') = (surface IS NULL AND client_id IS NULL)),
 CHECK (form='lane' OR origin='human')
) WITHOUT ROWID;
-- A destroy the host starts on its own is recorded once per environment.
CREATE UNIQUE INDEX cloud_destroy_ops_auto_once
 ON cloud_destroy_ops(provider, env_name) WHERE origin='lane_close';
-- `confirmed` means the provider verified that the environment is gone; nothing else does.
CREATE TABLE cloud_destroy_outcomes (
 op_id INTEGER PRIMARY KEY CHECK (typeof(op_id)='integer' AND op_id > 0),
 outcome TEXT NOT NULL CHECK (outcome IN
   ('confirmed','not_found','not_confirmed','unknown','not_sent')),
 at_ns INTEGER NOT NULL
) WITHOUT ROWID;
-- The end of a lane's ownership of an environment, which is not a confirmed destroy.
CREATE TABLE cloud_env_ends (
 provider TEXT NOT NULL,
 env_name TEXT NOT NULL CHECK (length(env_name) BETWEEN 1 AND 63
   AND env_name GLOB '[a-z]*' AND env_name NOT GLOB '*[^a-z0-9-]*'),
 thread_id TEXT NOT NULL,
 incarnation INTEGER NOT NULL
   CHECK (typeof(incarnation)='integer' AND incarnation BETWEEN 1 AND 4294967295),
 cause TEXT NOT NULL CHECK (cause IN ('absent','not_found')),
 epoch INTEGER NOT NULL CHECK (typeof(epoch)='integer' AND epoch > 0),
 at_ns INTEGER NOT NULL,
 PRIMARY KEY (provider, env_name)
) WITHOUT ROWID;
CREATE TRIGGER cloud_destroy_ops_immutable BEFORE UPDATE ON cloud_destroy_ops
BEGIN SELECT RAISE(ABORT,'cloud destroy records are immutable'); END;
CREATE TRIGGER cloud_destroy_ops_kept BEFORE DELETE ON cloud_destroy_ops
BEGIN SELECT RAISE(ABORT,'cloud destroy records are kept'); END;
CREATE TRIGGER cloud_destroy_outcomes_immutable BEFORE UPDATE ON cloud_destroy_outcomes
BEGIN SELECT RAISE(ABORT,'cloud destroy outcomes are immutable'); END;
CREATE TRIGGER cloud_destroy_outcomes_kept BEFORE DELETE ON cloud_destroy_outcomes
BEGIN SELECT RAISE(ABORT,'cloud destroy outcomes are kept'); END;
CREATE TRIGGER cloud_env_ends_immutable BEFORE UPDATE ON cloud_env_ends
BEGIN SELECT RAISE(ABORT,'cloud environment end records are immutable'); END;
CREATE TRIGGER cloud_env_ends_kept BEFORE DELETE ON cloud_env_ends
BEGIN SELECT RAISE(ABORT,'cloud environment end records are kept'); END;
-- INSERT OR REPLACE deletes a conflicting row without firing the DELETE trigger
-- (recursive_triggers is off), so every conflict is refused before the insert.
CREATE TRIGGER cloud_destroy_ops_admit BEFORE INSERT ON cloud_destroy_ops
WHEN EXISTS(SELECT 1 FROM cloud_destroy_ops d WHERE d.op_id = NEW.op_id)
  OR NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
  OR (NEW.form = 'lane' AND NOT EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.thread_id = NEW.thread_id AND i.incarnation = NEW.incarnation
         AND i.provider = NEW.provider AND i.env_name = NEW.env_name))
  OR (NEW.origin = 'lane_close' AND (
       NOT EXISTS(SELECT 1 FROM cloud_environments b
         WHERE b.thread_id = NEW.thread_id AND b.destroy_requested_at_ns IS NOT NULL)
       OR EXISTS(SELECT 1 FROM cloud_destroy_ops d
         WHERE d.provider = NEW.provider AND d.env_name = NEW.env_name
           AND d.origin = 'lane_close')))
  OR (NEW.form = 'orphan' AND EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.provider = NEW.provider AND i.env_name = NEW.env_name))
BEGIN SELECT RAISE(ABORT,'cloud destroy refused'); END;
CREATE TRIGGER cloud_destroy_outcomes_admit BEFORE INSERT ON cloud_destroy_outcomes
WHEN NOT EXISTS(SELECT 1 FROM cloud_destroy_ops d WHERE d.op_id = NEW.op_id)
  OR EXISTS(SELECT 1 FROM cloud_destroy_outcomes o WHERE o.op_id = NEW.op_id)
BEGIN SELECT RAISE(ABORT,'cloud destroy outcome refused'); END;
CREATE TRIGGER cloud_env_ends_admit BEFORE INSERT ON cloud_env_ends
WHEN EXISTS(SELECT 1 FROM cloud_env_ends e
       WHERE e.provider = NEW.provider AND e.env_name = NEW.env_name)
  OR NOT EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.thread_id = NEW.thread_id AND i.incarnation = NEW.incarnation
         AND i.provider = NEW.provider AND i.env_name = NEW.env_name)
  OR NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
BEGIN SELECT RAISE(ABORT,'cloud environment end refused'); END;
