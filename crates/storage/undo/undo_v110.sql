-- Test fixture only: reproduce the v109 shape.
DROP TABLE discord_role_quiet;
ALTER TABLE discord_threads DROP COLUMN starter_id;
ALTER TABLE discord_threads DROP COLUMN creator_id;
ALTER TABLE discord_notices DROP COLUMN author_id;
DROP TABLE discord_role_pause;
DROP TABLE discord_role_attempt_channels;
DROP TABLE discord_role_attempts;
