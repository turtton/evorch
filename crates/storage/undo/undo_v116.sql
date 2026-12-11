-- Test fixture only: reproduce the v115 shape (one active link per thread, the local HEAD kept
-- by the thread state, the link-ended trigger of v98).
DROP TRIGGER pr_policy_link_ended;
CREATE TRIGGER pr_policy_link_ended AFTER UPDATE OF superseded_at_ns ON thread_pull_requests
WHEN NEW.superseded_at_ns IS NOT NULL AND OLD.superseded_at_ns IS NULL
BEGIN
 UPDATE pr_auto_fix_state SET enabled=0,stop_reason='unlinked',policy_revision=policy_revision+1,destination_thread_id=NULL,link_revision=NULL WHERE destination_thread_id=NEW.thread_id;
 UPDATE pr_notices SET phase='cancelled',payload=NULL WHERE destination_thread_id=NEW.thread_id AND phase IN ('reserved','ready');
 UPDATE lane_notifications SET state='obsolete' WHERE destination_thread_id=NEW.thread_id AND source_kind='pull_request_checks_failed' AND receipt_prompt_id IS NULL;
END;
DROP INDEX idx_thread_pull_requests_active_key;
CREATE UNIQUE INDEX idx_thread_pull_requests_active ON thread_pull_requests(thread_id) WHERE superseded_at_ns IS NULL;
ALTER TABLE thread_pull_requests DROP COLUMN local_head_observed_at_ns;
ALTER TABLE thread_pull_requests DROP COLUMN local_head_sha;
