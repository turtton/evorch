-- A thread can hold several active pull request links (a person links more than one pull request
-- to the work of a thread). What used to be unique per thread is now unique per pull request:
-- the same pull request cannot be linked twice to a thread, but a thread can link many.
-- The table is not rebuilt: link ids, `sqlite_sequence`, rows and their triggers stay as they were.
DROP INDEX idx_thread_pull_requests_active;
CREATE UNIQUE INDEX idx_thread_pull_requests_active_key
    ON thread_pull_requests(thread_id, provider, host, repository, number)
    WHERE superseded_at_ns IS NULL;

-- The local HEAD a thread observed belongs to one link, so it is kept on the link row. The
-- columns are read one link at a time only (never by a scan of many links). A link that ended
-- cannot be updated any more (`thread_pull_requests_immutable`), so its observation is frozen.
ALTER TABLE thread_pull_requests ADD COLUMN local_head_sha TEXT;
ALTER TABLE thread_pull_requests ADD COLUMN local_head_observed_at_ns INTEGER
    CHECK ((local_head_sha IS NULL) = (local_head_observed_at_ns IS NULL));

-- Moves the observation a thread kept (for its one link) onto that link. The columns of
-- `thread_pull_request_state` stay (its CHECK constraints refer to them, so they cannot be
-- dropped) but are empty and unused from now on. A tombstoned thread is skipped: the fence
-- triggers refuse every write for it.
UPDATE thread_pull_requests
   SET local_head_sha = (SELECT s.local_head_sha FROM thread_pull_request_state AS s
                          WHERE s.thread_id = thread_pull_requests.thread_id),
       local_head_observed_at_ns = (SELECT s.local_head_observed_at_ns
                                      FROM thread_pull_request_state AS s
                                     WHERE s.thread_id = thread_pull_requests.thread_id)
 WHERE superseded_at_ns IS NULL
   AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones)
   AND EXISTS (SELECT 1 FROM thread_pull_request_state AS s
                WHERE s.thread_id = thread_pull_requests.thread_id
                  AND s.local_head_sha IS NOT NULL
                  AND s.local_head_link_revision = thread_pull_requests.link_revision);
UPDATE thread_pull_request_state
   SET local_head_link_revision = NULL, local_head_sha = NULL, local_head_observed_at_ns = NULL
 WHERE local_head_sha IS NOT NULL
   AND thread_id NOT IN (SELECT thread_id FROM thread_tombstones);

-- Ending one link now ends the side effects of that pull request only: the policy, the notices
-- and the delivery rows that belong to its key, not those of the other pull requests the thread
-- has linked. `json_array` gives the key the code stores (`key_id`).
DROP TRIGGER pr_policy_link_ended;
CREATE TRIGGER pr_policy_link_ended AFTER UPDATE OF superseded_at_ns ON thread_pull_requests
WHEN NEW.superseded_at_ns IS NOT NULL AND OLD.superseded_at_ns IS NULL
BEGIN
 UPDATE pr_auto_fix_state SET enabled=0,stop_reason='unlinked',policy_revision=policy_revision+1,destination_thread_id=NULL,link_revision=NULL WHERE destination_thread_id=NEW.thread_id AND pr_key=json_array(NEW.provider,NEW.host,NEW.repository,NEW.number);
 UPDATE pr_notices SET phase='cancelled',payload=NULL WHERE destination_thread_id=NEW.thread_id AND pr_key=json_array(NEW.provider,NEW.host,NEW.repository,NEW.number) AND phase IN ('reserved','ready');
 UPDATE lane_notifications SET state='obsolete' WHERE destination_thread_id=NEW.thread_id AND source_kind='pull_request_checks_failed' AND pr_key=json_array(NEW.provider,NEW.host,NEW.repository,NEW.number) AND receipt_prompt_id IS NULL;
END;
