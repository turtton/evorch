-- An explicit lane close no longer archives the lane at once: the close starts a grace period.
-- `explicit_close_at_ns` is that start (set in the same statement as `current_close_id`);
-- `close_archived_at_ns` is the moment the grace sweep decided to archive the lane. Both live on
-- the lane, not on `lane_closes`, whose history stays immutable. Closes recorded before this
-- migration keep their `lane_closes.archive_at_ns`, so they stay archived as they were.
ALTER TABLE lanes ADD COLUMN explicit_close_at_ns INTEGER;
ALTER TABLE lanes ADD COLUMN close_archived_at_ns INTEGER;
-- The sweep's candidates: lanes in their grace period, oldest first.
CREATE INDEX lane_close_archive_due ON lanes(explicit_close_at_ns, lane_id)
WHERE explicit_close_at_ns IS NOT NULL AND close_archived_at_ns IS NULL;

-- Whatever clears the close (input, report, brief, management, detach) goes through
-- `current_close_id`, so this one trigger also ends the grace period and the archive decision.
DROP TRIGGER lane_close_projection_update;
CREATE TRIGGER lane_close_projection_update AFTER UPDATE OF current_close_id ON lanes
WHEN OLD.current_close_id IS NOT NEW.current_close_id
BEGIN
 UPDATE lanes SET close_projection_pending=1 WHERE lane_id=NEW.lane_id
  AND (OLD.close_archived_at_ns IS NOT NULL OR EXISTS (SELECT 1 FROM lane_closes c
       WHERE c.lane_id=NEW.lane_id AND c.close_id IN (OLD.current_close_id,NEW.current_close_id)
         AND c.archive_at_ns IS NOT NULL));
 UPDATE lanes SET explicit_close_at_ns=NULL, close_archived_at_ns=NULL
  WHERE lane_id=NEW.lane_id AND NEW.current_close_id IS NULL
   AND (explicit_close_at_ns IS NOT NULL OR close_archived_at_ns IS NOT NULL);
END;

-- While a close stands, the two columns change only in the intended steps: set the start with the
-- close, decide the archive once, and clear both together when the close is cleared.
CREATE TRIGGER lane_close_archive_guard BEFORE UPDATE OF explicit_close_at_ns, close_archived_at_ns ON lanes
WHEN NOT (
  (NEW.explicit_close_at_ns IS OLD.explicit_close_at_ns AND NEW.close_archived_at_ns IS OLD.close_archived_at_ns)
  OR (NEW.current_close_id IS NULL AND NEW.explicit_close_at_ns IS NULL AND NEW.close_archived_at_ns IS NULL)
  OR (NEW.current_close_id IS NOT NULL AND OLD.explicit_close_at_ns IS NULL AND NEW.explicit_close_at_ns IS NOT NULL
      AND OLD.close_archived_at_ns IS NULL AND NEW.close_archived_at_ns IS NULL)
  OR (NEW.current_close_id IS NOT NULL AND NEW.explicit_close_at_ns IS NOT NULL
      AND NEW.explicit_close_at_ns IS OLD.explicit_close_at_ns
      AND OLD.close_archived_at_ns IS NULL AND NEW.close_archived_at_ns IS NOT NULL))
BEGIN SELECT RAISE(ABORT, 'a standing lane close keeps its grace start and archive decision'); END;

-- An explicit close stops the lane's own PR monitoring and auto-fix at once (the same three
-- statements as `pr_policy_archived`); descendants stop when the lane is archived.
CREATE TRIGGER pr_policy_lane_closed AFTER UPDATE OF explicit_close_at_ns ON lanes
WHEN NEW.explicit_close_at_ns IS NOT NULL AND OLD.explicit_close_at_ns IS NULL
BEGIN
 UPDATE pr_auto_fix_state SET enabled=0,stop_reason='lane_closed',policy_revision=policy_revision+1,destination_thread_id=NULL,link_revision=NULL WHERE destination_thread_id=NEW.thread_id;
 UPDATE pr_notices SET phase='cancelled',payload=NULL WHERE destination_thread_id=NEW.thread_id AND phase IN ('reserved','ready');
 UPDATE lane_notifications SET state='obsolete' WHERE destination_thread_id=NEW.thread_id AND source_kind='pull_request_checks_failed' AND receipt_prompt_id IS NULL;
END;
