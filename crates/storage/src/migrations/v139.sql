-- A person may dispose of an environment that only a row names (ADR 0056, U3b-5). Only
-- the admission trigger of destroys is replaced: no table changes and no row is read or
-- rewritten. An orphan destroy is now refused only for the name of an incarnation row whose
-- thread is TEXT and whose creation time is an integer, the same predicate as
-- `record_destroy`. Limit: a TEXT thread that is not valid UTF-8 satisfies the predicate
-- although the row cannot be read, so its name stays refused.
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
       WHERE i.provider = NEW.provider AND i.env_name = NEW.env_name
         AND typeof(i.thread_id) = 'text' AND typeof(i.created_at_ns) = 'integer'))
BEGIN SELECT RAISE(ABORT,'cloud destroy refused'); END;
