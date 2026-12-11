-- Test fixture only: reproduce the v114 shape.
DROP TABLE federated_questions;
DROP TABLE federation_notices;
DROP TABLE federation_outbound;
DROP TABLE federated_lanes;
DROP TABLE federation_bindings;
DROP TABLE federation_link_identity;
CREATE TABLE v115_lane_notifications AS SELECT notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id FROM lane_notifications WHERE source_kind<>'federation';
DROP TABLE lane_notifications;
CREATE TABLE lane_notifications (
 notification_id TEXT PRIMARY KEY,
 source_kind TEXT NOT NULL DEFAULT 'lane' CHECK(source_kind IN ('lane','pull_request_checks_failed','reminder')),
 lane_id TEXT REFERENCES lanes(lane_id) ON DELETE CASCADE,
 pr_key TEXT,
 reminder_id TEXT REFERENCES reminders(id),
 source_key TEXT GENERATED ALWAYS AS (CASE source_kind WHEN 'lane' THEN lane_id WHEN 'reminder' THEN reminder_id ELSE pr_key END) STORED,
 management_revision INTEGER NOT NULL CHECK(management_revision >= 1),
 event_kind TEXT NOT NULL,
 semantic_key TEXT NOT NULL,
 source_thread_id TEXT NOT NULL,
 destination_thread_id TEXT NOT NULL,
 payload TEXT NOT NULL CHECK(OCTET_LENGTH(payload) <= 4096),
 state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','acked','obsolete')),
 claim_epoch INTEGER,
 receipt_prompt_id TEXT UNIQUE,
 CHECK((source_kind='lane' AND lane_id IS NOT NULL AND pr_key IS NULL AND reminder_id IS NULL) OR
       (source_kind='pull_request_checks_failed' AND lane_id IS NULL AND pr_key IS NOT NULL AND reminder_id IS NULL) OR
       (source_kind='reminder' AND lane_id IS NULL AND pr_key IS NULL AND reminder_id IS NOT NULL
         AND source_thread_id=destination_thread_id AND notification_id='reminder:'||reminder_id)),
 UNIQUE(source_kind,source_key,management_revision,event_kind,semantic_key)
);
INSERT INTO lane_notifications(notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id) SELECT notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id FROM v115_lane_notifications;
DROP TABLE v115_lane_notifications;
CREATE INDEX lane_notifications_pending ON lane_notifications(destination_thread_id,source_kind,state,notification_id);
CREATE INDEX lane_notifications_reminder ON lane_notifications(reminder_id) WHERE reminder_id IS NOT NULL;
CREATE TRIGGER fence_lane_notifications_insert BEFORE INSERT ON lane_notifications
WHEN NEW.source_thread_id IN (SELECT thread_id FROM thread_tombstones) OR NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones) OR EXISTS (SELECT 1 FROM lanes WHERE lane_id=NEW.lane_id AND thread_id IN (SELECT thread_id FROM thread_tombstones))
BEGIN SELECT RAISE(ABORT,'run or thread is tombstoned'); END;
CREATE TRIGGER fence_lane_notifications_update BEFORE UPDATE ON lane_notifications
WHEN (NEW.source_thread_id IN (SELECT thread_id FROM thread_tombstones)
 AND NOT (OLD.source_kind='lane' AND NEW.source_kind='lane'
  AND OLD.event_kind IN ('answer','instruction') AND NEW.event_kind=OLD.event_kind
  AND NEW.notification_id=OLD.notification_id AND NEW.lane_id=OLD.lane_id
  AND NEW.source_thread_id=OLD.source_thread_id AND NEW.destination_thread_id=OLD.destination_thread_id
  AND NEW.semantic_key=OLD.semantic_key AND NEW.pr_key IS OLD.pr_key))
 OR NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
 OR EXISTS (SELECT 1 FROM lanes WHERE lane_id=NEW.lane_id AND thread_id IN (SELECT thread_id FROM thread_tombstones))
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
