-- The instructions left unreceived from before a management change withdrew them: those of a
-- closed lane and those of an earlier management revision, by the lane of their ledger entry.
-- Rows the tombstone fence keeps, and lanes whose columns do not decode, are left as they are.
INSERT INTO lane_instruction_withdrawals(lane_id,withdrawn_instructions,cause,change_revision,notice,recorded_at_ns)
SELECT l.lane_id, COUNT(*),
  CASE WHEN l.current_close_id IS NOT NULL THEN 'update_closed_lane' ELSE 'update_earlier_management' END,
  l.management_revision, 'not_yet', CAST(strftime('%s','now') AS INTEGER)*1000000000
FROM lanes l JOIN lane_instructions i ON i.lane_id=l.lane_id
JOIN lane_notifications n ON n.notification_id=i.notification_id
WHERE typeof(l.lane_id)='text' AND typeof(l.management_revision)='integer'
  AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
  AND n.source_kind='lane' AND n.state='pending' AND n.receipt_prompt_id IS NULL AND (n.event_kind IN ('answer','instruction') OR n.source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND NOT EXISTS(SELECT 1 FROM lanes x WHERE x.lane_id=n.lane_id AND x.thread_id IN (SELECT thread_id FROM thread_tombstones))
  AND (l.current_close_id IS NOT NULL
       OR i.accepted_management_revision IS NOT l.management_revision
       OR n.management_revision IS NOT l.management_revision)
GROUP BY l.lane_id;
UPDATE lane_notifications SET state='obsolete' WHERE rowid IN (
SELECT n.rowid FROM lanes l JOIN lane_instructions i ON i.lane_id=l.lane_id
JOIN lane_notifications n ON n.notification_id=i.notification_id
WHERE typeof(l.lane_id)='text' AND typeof(l.management_revision)='integer'
  AND l.thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
  AND n.source_kind='lane' AND n.state='pending' AND n.receipt_prompt_id IS NULL AND (n.event_kind IN ('answer','instruction') OR n.source_thread_id NOT IN (SELECT thread_id FROM thread_tombstones)) AND n.destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones) AND NOT EXISTS(SELECT 1 FROM lanes x WHERE x.lane_id=n.lane_id AND x.thread_id IN (SELECT thread_id FROM thread_tombstones))
  AND (l.current_close_id IS NOT NULL
       OR i.accepted_management_revision IS NOT l.management_revision
       OR n.management_revision IS NOT l.management_revision));
