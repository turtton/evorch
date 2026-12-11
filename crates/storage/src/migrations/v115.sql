-- Core federation, local side (ADR 0050). The lead's core keeps, per registered cluster
-- (binding), the position it has durably accepted in the cluster's journal; the lanes it opened
-- there; the operations it still has to send; and every notice it accepted, which the existing
-- lane outbox then presents to the lead (a new outbox source).
--
-- `lane_notifications` needs a wider source CHECK, which SQLite only allows by rebuilding the
-- table. The rows are parked in a plain table, as v104 did, and restored unchanged.
CREATE TABLE v115_lane_notifications AS SELECT notification_id,source_kind,lane_id,pr_key,reminder_id,management_revision,event_kind,semantic_key,source_thread_id,destination_thread_id,payload,state,claim_epoch,receipt_prompt_id FROM lane_notifications;
DROP TABLE lane_notifications;
CREATE TABLE lane_notifications (
 notification_id TEXT PRIMARY KEY,
 source_kind TEXT NOT NULL DEFAULT 'lane' CHECK(source_kind IN ('lane','pull_request_checks_failed','reminder','federation')),
 lane_id TEXT REFERENCES lanes(lane_id) ON DELETE CASCADE,
 pr_key TEXT,
 reminder_id TEXT REFERENCES reminders(id),
 federation_key TEXT,
 source_key TEXT GENERATED ALWAYS AS (CASE source_kind WHEN 'lane' THEN lane_id WHEN 'reminder' THEN reminder_id WHEN 'federation' THEN federation_key ELSE pr_key END) STORED,
 management_revision INTEGER NOT NULL CHECK(management_revision >= 1),
 event_kind TEXT NOT NULL,
 semantic_key TEXT NOT NULL,
 source_thread_id TEXT NOT NULL,
 destination_thread_id TEXT NOT NULL,
 payload TEXT NOT NULL CHECK(OCTET_LENGTH(payload) <= 4096),
 state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','acked','obsolete')),
 claim_epoch INTEGER,
 receipt_prompt_id TEXT UNIQUE,
 CHECK((source_kind='lane' AND lane_id IS NOT NULL AND pr_key IS NULL AND reminder_id IS NULL AND federation_key IS NULL) OR
       (source_kind='pull_request_checks_failed' AND lane_id IS NULL AND pr_key IS NOT NULL AND reminder_id IS NULL AND federation_key IS NULL) OR
       (source_kind='reminder' AND lane_id IS NULL AND pr_key IS NULL AND reminder_id IS NOT NULL AND federation_key IS NULL
         AND source_thread_id=destination_thread_id AND notification_id='reminder:'||reminder_id) OR
       (source_kind='federation' AND lane_id IS NULL AND pr_key IS NULL AND reminder_id IS NULL AND federation_key IS NOT NULL)),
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

-- This core's name toward every cluster it registers with.
CREATE TABLE federation_link_identity (
 id INTEGER PRIMARY KEY CHECK(id = 1),
 peer_id TEXT NOT NULL CHECK(length(peer_id) >= 16)
);
INSERT INTO federation_link_identity(id, peer_id) VALUES (1, 'peer-' || lower(hex(randomblob(16))));

-- One binding per registered (kube context, namespace). `cursor` is the last journal sequence
-- accepted, `anchor_*` identify that row, and `head_seen` is the highest head the cluster has
-- reported. A halted binding sends and fetches nothing until a human intervenes.
CREATE TABLE federation_bindings (
 binding_id TEXT PRIMARY KEY,
 cluster TEXT NOT NULL,
 kube_context TEXT NOT NULL,
 namespace TEXT NOT NULL,
 instance_id TEXT,
 cursor INTEGER NOT NULL DEFAULT 0 CHECK(cursor >= 0),
 head_seen INTEGER NOT NULL DEFAULT 0 CHECK(head_seen >= cursor),
 anchor_notice_id TEXT,
 anchor_sha TEXT,
 halted_reason TEXT,
 halted_detail TEXT,
 halted_at_ns INTEGER,
 questions_dirty INTEGER NOT NULL DEFAULT 0
);

-- A lane opened on a cluster, as the lead sees it. It is never a row of `lanes`.
CREATE TABLE federated_lanes (
 lane_id TEXT PRIMARY KEY,
 lead_thread_id TEXT NOT NULL,
 creation_key TEXT NOT NULL,
 request_hash TEXT NOT NULL,
 binding_id TEXT NOT NULL REFERENCES federation_bindings(binding_id),
 remote_project_id TEXT NOT NULL,
 policy TEXT NOT NULL CHECK(policy IN ('attached','summary')),
 objective_preview TEXT NOT NULL,
 remote_lane_id TEXT,
 state TEXT NOT NULL CHECK(state IN ('opening','open','open_failed','closed','ended','lost')),
 current_json TEXT,
 states_read_ns INTEGER NOT NULL DEFAULT 0,
 priority INTEGER NOT NULL DEFAULT 0,
 activity_ns INTEGER NOT NULL,
 created_at_ns INTEGER NOT NULL,
 UNIQUE(lead_thread_id, creation_key)
);
CREATE UNIQUE INDEX federated_lanes_remote ON federated_lanes(binding_id, remote_lane_id) WHERE remote_lane_id IS NOT NULL;
CREATE INDEX federated_lanes_lead ON federated_lanes(lead_thread_id, activity_ns DESC, lane_id);

-- Operations to send, in the order they were made. `attempted` is committed before the first
-- send, so a halted binding can tell an operation that may have reached the cluster from one
-- that never left.
CREATE TABLE federation_outbound (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 binding_id TEXT NOT NULL REFERENCES federation_bindings(binding_id),
 op_id TEXT NOT NULL,
 lane_id TEXT NOT NULL REFERENCES federated_lanes(lane_id),
 kind TEXT NOT NULL CHECK(kind IN ('open','send','close','answer')),
 payload_json TEXT NOT NULL,
 request_hash TEXT NOT NULL,
 attempted INTEGER NOT NULL DEFAULT 0,
 state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','done','rejected','unknown')),
 result_json TEXT,
 created_at_ns INTEGER NOT NULL,
 UNIQUE(binding_id, op_id)
);
CREATE INDEX federation_outbound_pending ON federation_outbound(binding_id, state, id);

-- Every notice accepted from a cluster journal (stream = the cluster's instance id) or raised
-- by this core about the link (stream = 'local'). `(binding, stream, seq)` and
-- `(binding, stream, notice_id)` are both unique: a different record under a known key stops
-- the binding instead of being ignored.
CREATE TABLE federation_notices (
 binding_id TEXT NOT NULL REFERENCES federation_bindings(binding_id),
 stream TEXT NOT NULL,
 seq INTEGER NOT NULL CHECK(seq >= 1),
 notice_id TEXT NOT NULL,
 lane_id TEXT,
 remote_lane_id TEXT NOT NULL,
 kind TEXT NOT NULL,
 terminal INTEGER NOT NULL CHECK(terminal IN (0, 1)),
 envelope_sha TEXT NOT NULL,
 body_sha256 TEXT NOT NULL,
 body_json TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('accepted','quarantined')),
 reason TEXT,
 notification_id TEXT UNIQUE,
 destination_thread_id TEXT,
 PRIMARY KEY(binding_id, stream, seq),
 UNIQUE(binding_id, stream, notice_id)
) WITHOUT ROWID;

-- The unanswered lead-addressed questions of federated lanes, as last read from the cluster.
CREATE TABLE federated_questions (
 lane_id TEXT NOT NULL REFERENCES federated_lanes(lane_id),
 question_id TEXT NOT NULL,
 group_id TEXT NOT NULL,
 management_revision INTEGER NOT NULL,
 routing_revision INTEGER NOT NULL,
 question_json TEXT NOT NULL,
 pending INTEGER NOT NULL DEFAULT 1,
 PRIMARY KEY(lane_id, question_id)
) WITHOUT ROWID;
