-- Only standing closes on live lanes acquire a reason. Tombstoned lane rows
-- can still await reclaim; leave them behind the existing deletion fences.
-- Mark just these lanes pending while their reason is still NULL, since the
-- v85 trigger only sees changes of current_close_id.
UPDATE lanes SET close_projection_pending=1
WHERE current_close_id IS NOT NULL
 AND NOT EXISTS (SELECT 1 FROM thread_tombstones t WHERE t.thread_id=lanes.thread_id)
 AND NOT EXISTS (SELECT 1 FROM run_tombstones r WHERE r.run_id=lanes.root_run_id)
 AND EXISTS (
     SELECT 1 FROM lane_closes c
     WHERE c.close_id=lanes.current_close_id AND c.lane_id=lanes.lane_id
       AND c.archive_at_ns IS NULL
 );

-- The migration transaction is the only exception to immutable close history.
DROP TRIGGER lane_close_immutable;
UPDATE lane_closes
SET archive_at_ns=unixepoch('now') * 1000000000
    + CAST(substr(strftime('%f','now'),4) AS INTEGER) * 1000000
WHERE archive_at_ns IS NULL AND close_id IN (
    SELECT l.current_close_id FROM lanes l
    JOIN lane_closes c ON c.close_id=l.current_close_id AND c.lane_id=l.lane_id
    WHERE l.close_projection_pending=1
      AND NOT EXISTS (SELECT 1 FROM thread_tombstones t WHERE t.thread_id=l.thread_id)
      AND NOT EXISTS (SELECT 1 FROM run_tombstones r WHERE r.run_id=l.root_run_id)
);
CREATE TRIGGER lane_close_immutable BEFORE UPDATE ON lane_closes
BEGIN SELECT RAISE(ABORT,'lane close history is immutable'); END;
