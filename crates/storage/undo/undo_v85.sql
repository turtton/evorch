DROP TRIGGER lane_close_projection_update;
DROP INDEX lane_close_projection_pending;
ALTER TABLE lanes DROP COLUMN close_projection_pending;
ALTER TABLE lane_closes DROP COLUMN archive_at_ns;
