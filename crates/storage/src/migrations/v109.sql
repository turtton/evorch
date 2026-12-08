-- Discord single-message deletion ledger (ADR 0049 §4). A deletion is decided before the DELETE and
-- what became of it is recorded after, so a restart, a second caller or a second thread of the same
-- parent cannot add one. It is not the reply ledger: the reply tables keep their own rows, budget and
-- stop exactly as they were. Only opaque IDs and states are kept, never the text of a message.
-- `channel_id` is the registered parent (the scope of the budget and of the stop, threads included);
-- `target_channel_id` is where the message is: the parent or one of its threads.
CREATE TABLE discord_delete_attempts (
 attempt_id INTEGER PRIMARY KEY,
 bot_user_id TEXT NOT NULL,
 channel_id TEXT NOT NULL,
 target_channel_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 policy INTEGER NOT NULL CHECK(policy >= 1),
 target_message_id TEXT NOT NULL,
 call_id TEXT NOT NULL,
 -- reserved: written before the DELETE. deleted: Discord removed the message. not_deleted: Discord
 -- did not. unknown: it may have; nothing is deleted again until the owner lifts the stop.
 state TEXT NOT NULL DEFAULT 'reserved' CHECK(state IN ('reserved','deleted','not_deleted','unknown')),
 -- The core that reserved it: a reservation of another core is a crash between the reservation and
 -- its result.
 core_epoch TEXT NOT NULL,
 reserved_at INTEGER NOT NULL,
 settled_at INTEGER,
 CHECK((state = 'reserved') = (settled_at IS NULL))
);
-- One message is deleted once. An attempt that certainly did not reach Discord frees the target; an
-- uncertain one never does.
CREATE UNIQUE INDEX discord_delete_target_taken ON discord_delete_attempts(target_channel_id, target_message_id)
 WHERE state IN ('reserved','deleted','unknown');
CREATE INDEX discord_delete_budget ON discord_delete_attempts(bot_user_id, channel_id, reserved_at);
-- A row means deletions of the bot in the parent channel are stopped until the owner says otherwise.
-- It outlives a changed connection or policy on purpose.
CREATE TABLE discord_delete_pause (
 bot_user_id TEXT NOT NULL,
 channel_id TEXT NOT NULL,
 reason TEXT NOT NULL CHECK(reason IN ('outcome_unknown','unauthorized','forbidden','identity')),
 paused_at INTEGER NOT NULL,
 PRIMARY KEY(bot_user_id, channel_id)
);
