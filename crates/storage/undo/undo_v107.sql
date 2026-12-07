-- Test fixture only: reproduce the v106 shape. Discarded positions cannot be restored.
ALTER TABLE discord_scan_state ADD COLUMN unattended_batches INTEGER NOT NULL DEFAULT 0 CHECK(unattended_batches >= 0);
UPDATE discord_scan_state SET unattended_batches=COALESCE(
  (SELECT a.unattended_batches FROM discord_intake_attention a
    WHERE a.destination_thread_id=discord_scan_state.destination_thread_id),0);
DROP TABLE discord_intake_attention;
ALTER TABLE discord_scan_state DROP COLUMN retired_through;
ALTER TABLE discord_scan_state DROP COLUMN floor_message_id;
