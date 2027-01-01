-- Cloud lane idle destroy records (ADR 0056, U3b-4a-ii). No existing row is read or
-- rewritten: the new column has no CHECK and the new table starts empty. No product path
-- writes either.

-- Why the host destroys on its own. NULL: the close of the lane. 'idle': the lane was not
-- used for the idle period. Only a host destroy of a lane has a cause.
ALTER TABLE cloud_destroy_ops ADD COLUMN host_cause TEXT;
DROP TRIGGER cloud_destroy_ops_admit;
CREATE TRIGGER cloud_destroy_ops_admit BEFORE INSERT ON cloud_destroy_ops
WHEN EXISTS(SELECT 1 FROM cloud_destroy_ops d WHERE d.op_id = NEW.op_id)
  OR NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
  OR (NEW.form = 'lane' AND NOT EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.thread_id = NEW.thread_id AND i.incarnation = NEW.incarnation
         AND i.provider = NEW.provider AND i.env_name = NEW.env_name))
  OR (NEW.host_cause IS NOT NULL AND (NEW.host_cause IS NOT 'idle'
       OR NEW.origin IS NOT 'lane_close' OR NEW.form IS NOT 'lane'))
  OR (NEW.origin = 'lane_close' AND (
       (NEW.host_cause IS NULL AND NOT EXISTS(SELECT 1 FROM cloud_environments b
         WHERE b.thread_id = NEW.thread_id AND b.destroy_requested_at_ns IS NOT NULL))
    OR (NEW.host_cause = 'idle' AND NOT EXISTS(SELECT 1 FROM cloud_environments b
         WHERE b.thread_id = NEW.thread_id))
    OR EXISTS(SELECT 1 FROM cloud_destroy_ops d
         WHERE d.provider = NEW.provider AND d.env_name = NEW.env_name
           AND d.origin = 'lane_close')))
  OR (NEW.form = 'orphan' AND EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.provider = NEW.provider AND i.env_name = NEW.env_name))
BEGIN SELECT RAISE(ABORT,'cloud destroy refused'); END;

-- The last use of the environment of an incarnation and the hold that was last saved with
-- it. One row per incarnation, updated in place and never removed.
CREATE TABLE cloud_env_uses (
 thread_id TEXT NOT NULL,
 incarnation INTEGER NOT NULL
   CHECK (typeof(incarnation)='integer' AND incarnation BETWEEN 1 AND 4294967295),
 provider TEXT NOT NULL,
 env_name TEXT NOT NULL CHECK (length(env_name) BETWEEN 1 AND 63
   AND env_name GLOB '[a-z]*' AND env_name NOT GLOB '*[^a-z0-9-]*'),
 last_used_at_ns INTEGER NOT NULL CHECK (typeof(last_used_at_ns)='integer'),
 basis TEXT NOT NULL CHECK (basis IN ('use','restore')),
 hold_kind TEXT CHECK (hold_kind IS NULL OR hold_kind IN ('unfinished','unsettled',
   'unstated','gate_unreadable','gate_missing','contradictory')),
 hold_call_id TEXT CHECK (hold_call_id IS NULL OR length(hold_call_id) BETWEEN 1 AND 256),
 hold_since_ns INTEGER CHECK (hold_since_ns IS NULL OR typeof(hold_since_ns)='integer'),
 epoch INTEGER NOT NULL CHECK (typeof(epoch)='integer' AND epoch > 0),
 PRIMARY KEY (thread_id, incarnation),
 CHECK ((hold_kind IS NULL) = (hold_since_ns IS NULL)),
 CHECK (hold_call_id IS NULL OR hold_kind IS NOT NULL),
 CHECK ((hold_kind = 'unfinished') <= (hold_call_id IS NOT NULL))
) WITHOUT ROWID;
CREATE TRIGGER cloud_env_uses_kept BEFORE DELETE ON cloud_env_uses
BEGIN SELECT RAISE(ABORT,'cloud environment use records are kept'); END;
-- A row is inserted once and only updated afterwards. An insert of a stored key is refused,
-- which also refuses REPLACE (it would delete without the DELETE trigger) and UPSERT (its
-- BEFORE INSERT trigger runs before the conflict is resolved).
CREATE TRIGGER cloud_env_uses_admit BEFORE INSERT ON cloud_env_uses
WHEN EXISTS(SELECT 1 FROM cloud_env_uses u
       WHERE u.thread_id = NEW.thread_id AND u.incarnation = NEW.incarnation)
  OR NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
  OR NOT EXISTS(SELECT 1 FROM cloud_incarnations i
       WHERE i.thread_id = NEW.thread_id AND i.incarnation = NEW.incarnation
         AND i.provider = NEW.provider AND i.env_name = NEW.env_name)
BEGIN SELECT RAISE(ABORT,'cloud environment use refused'); END;
CREATE TRIGGER cloud_env_uses_update BEFORE UPDATE ON cloud_env_uses
WHEN NEW.epoch IS NOT (SELECT MAX(epoch) FROM cloud_restores)
  OR NEW.thread_id IS NOT OLD.thread_id OR NEW.incarnation IS NOT OLD.incarnation
  OR NEW.provider IS NOT OLD.provider OR NEW.env_name IS NOT OLD.env_name
BEGIN SELECT RAISE(ABORT,'cloud environment use refused'); END;
