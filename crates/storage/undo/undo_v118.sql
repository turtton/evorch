-- test-only reconstruction of the v117 lanes (no grace-period columns), not a production compatibility path.
DROP TRIGGER pr_policy_lane_closed;
DROP TRIGGER lane_close_archive_guard;
DROP TRIGGER lane_close_projection_update;
DROP INDEX lane_close_archive_due;
CREATE TRIGGER lane_close_projection_update AFTER UPDATE OF current_close_id ON lanes
WHEN OLD.current_close_id IS NOT NEW.current_close_id
 AND EXISTS (SELECT 1 FROM lane_closes c WHERE c.lane_id=NEW.lane_id
             AND c.close_id IN (OLD.current_close_id,NEW.current_close_id) AND c.archive_at_ns IS NOT NULL)
BEGIN
 UPDATE lanes SET close_projection_pending=1 WHERE lane_id=NEW.lane_id;
END;
ALTER TABLE lanes DROP COLUMN close_archived_at_ns;
ALTER TABLE lanes DROP COLUMN explicit_close_at_ns;
