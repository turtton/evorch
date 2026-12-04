-- Discord reply ledger (ADR 0047 §3). What may be sent is decided before the POST and
-- what became of it is recorded after, so a restart or a second caller cannot add a send.
-- Only opaque IDs, a digest and states are kept: never the reply text, nor the text of the
-- message answered.
CREATE TABLE discord_reply_attempts (
 attempt_id INTEGER PRIMARY KEY,
 bot_user_id TEXT NOT NULL,
 channel_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 policy INTEGER NOT NULL CHECK(policy >= 1),
 target_message_id TEXT NOT NULL,
 -- Binds the attempt to the one confirmed payload (connection, policy, destination,
 -- target, text and mention policy); a hash, not the text.
 digest TEXT NOT NULL,
 mode TEXT NOT NULL CHECK(mode IN ('auto','confirmed')),
 -- reserved: written before the POST. sent: Discord created the message. not_delivered:
 -- Discord did not. unknown: it may have; never posted again for this target.
 state TEXT NOT NULL DEFAULT 'reserved' CHECK(state IN ('reserved','sent','not_delivered','unknown')),
 -- The core that reserved it: a reservation of another core is a crash between the
 -- reservation and its result.
 core_epoch TEXT NOT NULL,
 reserved_at INTEGER NOT NULL,
 settled_at INTEGER,
 CHECK((state = 'reserved') = (settled_at IS NULL))
);
-- One message is answered once, whoever sent it and however it was approved. An attempt
-- that certainly did not reach Discord frees the target; an uncertain one never does.
CREATE UNIQUE INDEX discord_reply_target_taken ON discord_reply_attempts(channel_id, target_message_id)
 WHERE state IN ('reserved','sent','unknown');
CREATE INDEX discord_reply_budget ON discord_reply_attempts(bot_user_id, channel_id, mode, reserved_at);
-- A row means automatic and confirmed replies of the bot in the channel are stopped until
-- the owner says otherwise. It outlives a changed connection or policy on purpose.
CREATE TABLE discord_reply_pause (
 bot_user_id TEXT NOT NULL,
 channel_id TEXT NOT NULL,
 reason TEXT NOT NULL CHECK(reason IN ('outcome_unknown','unauthorized','forbidden','identity')),
 paused_at INTEGER NOT NULL,
 PRIMARY KEY(bot_user_id, channel_id)
);
