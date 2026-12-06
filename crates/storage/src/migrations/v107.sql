-- apply_migrations supplies the transaction and user_version guard.
-- Discord sources (ADR 0049 §1). The floor of a connection (the newest message when it began)
-- used to live in a file beside the host's epoch ledger. It is now committed with the baseline,
-- so a baseline that is stored always has its floor and a lost file cannot make a stored
-- position read as an empty one.
ALTER TABLE discord_scan_state ADD COLUMN floor_message_id TEXT;
-- A position of the earlier layout has no floor and cannot be served. It is discarded, not read as
-- an empty channel: the source takes a new baseline and its sync stays incomplete until the owner
-- acts. A row of a deleted thread is left to the retention sweep, which removes it.
UPDATE discord_scan_state
   SET initialized=0, cursor_message_id=NULL, scan_upper_message_id=NULL, scan_before_message_id=NULL,
       sync_incomplete=1
 WHERE initialized=1 AND destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones);
