-- Test fixture only: reproduce the v107 shape. The threads, their subscriptions and the notices of
-- threads cannot be restored.
DELETE FROM discord_notices WHERE kind<>'message' OR thread_id IS NOT NULL;
ALTER TABLE discord_notices DROP COLUMN thread_ref;
ALTER TABLE discord_notices DROP COLUMN source_ref;
ALTER TABLE discord_notices DROP COLUMN creator_role;
ALTER TABLE discord_notices DROP COLUMN thread_title;
ALTER TABLE discord_notices DROP COLUMN thread_id;
ALTER TABLE discord_notices DROP COLUMN kind;
DROP TABLE discord_threads;
ALTER TABLE discord_scan_state DROP COLUMN thread_floor_ms;
