-- Only new explicit closes carry a reason. Do not infer it from history.
ALTER TABLE lane_closes ADD COLUMN archive_at_ns INTEGER;
ALTER TABLE lanes ADD COLUMN close_projection_pending INTEGER NOT NULL DEFAULT 0 CHECK(close_projection_pending IN (0,1));
CREATE INDEX lane_close_projection_pending ON lanes(lane_id) WHERE close_projection_pending=1;
CREATE TRIGGER lane_close_projection_update AFTER UPDATE OF current_close_id ON lanes
WHEN OLD.current_close_id IS NOT NEW.current_close_id
 AND EXISTS (SELECT 1 FROM lane_closes c WHERE c.lane_id=NEW.lane_id
             AND c.close_id IN (OLD.current_close_id,NEW.current_close_id) AND c.archive_at_ns IS NOT NULL)
BEGIN
 UPDATE lanes SET close_projection_pending=1 WHERE lane_id=NEW.lane_id;
END;
