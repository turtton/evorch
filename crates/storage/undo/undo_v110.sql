-- Test fixture only: reproduce the v109 shape.
ALTER TABLE discord_notices DROP COLUMN author_id;
DROP TABLE discord_role_pause;
DROP TABLE discord_role_attempt_channels;
DROP TABLE discord_role_attempts;
