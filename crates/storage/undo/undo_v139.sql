-- test-only reconstruction of the orphan clause before v139 (the trigger of v133), not a
-- production compatibility path.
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
