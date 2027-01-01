-- test-only reconstruction of the v132 schema (no idle destroy cause and no environment use
-- records), not a production compatibility path.
DROP TABLE cloud_env_uses;
DROP TRIGGER cloud_destroy_ops_admit;
ALTER TABLE cloud_destroy_ops DROP COLUMN host_cause;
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
