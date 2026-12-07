-- apply_migrations supplies the transaction and user_version guard.
-- Discord sources (ADR 0049 §1). The floor of a connection (the newest message when it began)
-- used to live in a file beside the host's epoch ledger. It is now committed with the baseline,
-- so a baseline that is stored always has its floor and a lost file cannot make a stored
-- position read as an empty one.
ALTER TABLE discord_scan_state ADD COLUMN floor_message_id TEXT;
-- The newest connection generation of a source the host retired (the owner removed it, or it
-- moved to another destination): a scanner of it is refused, so a late page cannot bring back what
-- was retired. The position, the floor and the policy stay as evidence.
ALTER TABLE discord_scan_state ADD COLUMN retired_through INTEGER NOT NULL DEFAULT 0;
-- A position of the earlier layout has no floor and cannot be served. It is discarded, not read as
-- an empty channel: the source takes a new baseline and its sync stays incomplete until the owner
-- acts. A row of a deleted thread is left to the retention sweep, which removes it.
UPDATE discord_scan_state
   SET initialized=0, cursor_message_id=NULL, scan_upper_message_id=NULL, scan_before_message_id=NULL,
       sync_incomplete=1
 WHERE initialized=1 AND destination_thread_id NOT IN (SELECT thread_id FROM thread_tombstones);
-- The unattended-batch count belongs to the intake, not to any source: a source that is added,
-- removed or given to another intake must neither lift the count of one nor bring a count to
-- another. Counts the rows of the earlier layout held (the largest any row of a thread held) move
-- to the intake's own row.
CREATE TABLE discord_intake_attention (
 destination_thread_id TEXT PRIMARY KEY,
 unattended_batches INTEGER NOT NULL CHECK(unattended_batches >= 1)
);
INSERT INTO discord_intake_attention(destination_thread_id, unattended_batches)
  SELECT destination_thread_id, MAX(unattended_batches) FROM discord_scan_state
   WHERE unattended_batches >= 1 GROUP BY destination_thread_id;
ALTER TABLE discord_scan_state DROP COLUMN unattended_batches;
