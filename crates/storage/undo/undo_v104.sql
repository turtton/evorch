-- test-only reconstruction of the preceding reminder table, not a production compatibility path.
-- Series rows after the first have no one-time equivalent and are dropped with their outbox rows.
CREATE TABLE v104_lane_notifications AS SELECT notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id FROM lane_notifications
 WHERE reminder_id IS NULL OR reminder_id IN (SELECT id FROM reminders WHERE series_id IS NULL OR series_id=id);
CREATE TABLE v104_reminders AS SELECT id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,state,fired_at_ns,delivered_at_ns,receiver_run_id,wake_kind,delay_reason,failure_code,revision FROM reminders WHERE series_id IS NULL OR series_id=id;
DROP TABLE lane_notifications;
DROP TABLE reminders;
-- A scheduled task belongs to one project/thread, not the run that receives it.
CREATE TABLE reminders (
 id TEXT PRIMARY KEY,
 project_id TEXT NOT NULL,
 thread_id TEXT NOT NULL,
 created_at_ns INTEGER NOT NULL,
 due_at_ns INTEGER NOT NULL,
 body TEXT NOT NULL CHECK(OCTET_LENGTH(body) BETWEEN 1 AND 2048),
 creator_kind TEXT NOT NULL CHECK(creator_kind IN ('human','agent')),
 creator_run_id TEXT,
 creator_role TEXT,
 creation_key TEXT NOT NULL,
 time_spec TEXT NOT NULL,
 state TEXT NOT NULL DEFAULT 'scheduled' CHECK(state IN ('scheduled','pending','delivered','cancelled','failed')),
 fired_at_ns INTEGER,
 delivered_at_ns INTEGER,
 receiver_run_id TEXT,
 wake_kind TEXT CHECK(wake_kind IN ('running','restored')),
 delay_reason TEXT CHECK(delay_reason IN ('startup_overdue','archived','stopped','turn_boundary','retry')),
 failure_code TEXT CHECK(failure_code IN ('project_changed','ineligible_root_role')),
 revision INTEGER NOT NULL DEFAULT 1 CHECK(revision >= 1),
 CHECK((creator_kind='human' AND creator_run_id IS NULL AND creator_role IS NULL) OR
       (creator_kind='agent' AND creator_run_id IS NOT NULL AND creator_role IS NOT NULL)),
 CHECK((state='failed') = (failure_code IS NOT NULL)),
 CHECK((state='delivered') = (delivered_at_ns IS NOT NULL AND receiver_run_id IS NOT NULL AND wake_kind IS NOT NULL))
);
INSERT INTO reminders(id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,state,fired_at_ns,delivered_at_ns,receiver_run_id,wake_kind,delay_reason,failure_code,revision) SELECT id,project_id,thread_id,created_at_ns,due_at_ns,body,creator_kind,creator_run_id,creator_role,creation_key,time_spec,state,fired_at_ns,delivered_at_ns,receiver_run_id,wake_kind,delay_reason,CASE failure_code WHEN 'invalid_recurrence' THEN 'project_changed' ELSE failure_code END,revision FROM v104_reminders;
DROP TABLE v104_reminders;
CREATE UNIQUE INDEX reminder_creation ON reminders(project_id,thread_id,creator_kind,COALESCE(creator_run_id,''),creation_key);
CREATE INDEX reminder_due ON reminders(due_at_ns,id) WHERE state='scheduled';
CREATE INDEX reminder_history ON reminders(thread_id,due_at_ns,id);
CREATE INDEX reminder_undelivered ON reminders(thread_id,due_at_ns,id) WHERE state IN ('scheduled','pending');
CREATE INDEX reminder_agent_registrations ON reminders(thread_id,created_at_ns) WHERE creator_kind='agent';
CREATE INDEX reminder_receiver ON reminders(receiver_run_id,delivered_at_ns,id) WHERE state='delivered';
CREATE TRIGGER fence_reminders_insert BEFORE INSERT ON reminders
WHEN NEW.thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_reminders_update BEFORE UPDATE ON reminders
WHEN NEW.thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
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
INSERT INTO lane_notifications(notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id) SELECT notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id FROM v104_lane_notifications;
DROP TABLE v104_lane_notifications;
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
