-- Discord member-role ledger (ADR 0049 §4). Giving a person the one role the owner chose, and taking
-- it away again, is decided before the PUT or DELETE and what became of it is recorded after, so a
-- restart, a second caller, a second parent of the guild or a second project that uses the same bot
-- cannot add one. It is neither the reply ledger nor the deletion ledger: its budget, its stop and
-- its exclusion are its own. Only opaque IDs and states are kept: no text, no role list of a member,
-- no one who gave a role.
-- `guild_id` is the scope of the budget and of the stop (together with the bot), whatever parent
-- channel or thread the call came through. `channel_id` is that parent, for the record only.
CREATE TABLE discord_role_attempts (
 attempt_id INTEGER PRIMARY KEY,
 bot_user_id TEXT NOT NULL,
 guild_id TEXT NOT NULL,
 member_id TEXT NOT NULL,
 role_id TEXT NOT NULL,
 -- The state asked for: 1 gives the role, 0 takes it away.
 assigned INTEGER NOT NULL CHECK(assigned IN (0,1)),
 channel_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 policy INTEGER NOT NULL CHECK(policy >= 1),
 call_id TEXT NOT NULL,
 -- reserved: written before the request. applied: Discord did it and the member was read again.
 -- not_applied: Discord did not. unknown: it may have, or the result could not be confirmed; nothing is
 -- sent again until the owner lifts the stop. reconciled: an unknown attempt the owner has looked at.
 state TEXT NOT NULL DEFAULT 'reserved' CHECK(state IN ('reserved','applied','not_applied','unknown','reconciled')),
 -- The core that reserved it: a reservation of another core is a crash between the reservation and
 -- its result.
 core_epoch TEXT NOT NULL,
 reserved_at INTEGER NOT NULL,
 settled_at INTEGER,
 CHECK((state = 'reserved') = (settled_at IS NULL))
);
-- One member and role has one request under way, or of unknown outcome, at a time.
CREATE UNIQUE INDEX discord_role_member_busy ON discord_role_attempts(guild_id, member_id, role_id)
 WHERE state IN ('reserved','unknown');
CREATE INDEX discord_role_budget ON discord_role_attempts(bot_user_id, guild_id, reserved_at);
-- The parent channels whose notices of that member are held back while the attempt is reserved or of
-- unknown outcome: the connections that treat the role as a rule of their own. A connection that has no
-- rule for the role is not in it.
CREATE TABLE discord_role_attempt_channels (
 attempt_id INTEGER NOT NULL,
 channel_id TEXT NOT NULL,
 PRIMARY KEY(attempt_id, channel_id)
);
CREATE INDEX discord_role_attempt_channels_channel ON discord_role_attempt_channels(channel_id);
-- A row means role changes of the bot in the guild are stopped until the owner says otherwise. It
-- outlives a changed connection or policy on purpose.
CREATE TABLE discord_role_pause (
 bot_user_id TEXT NOT NULL,
 guild_id TEXT NOT NULL,
 reason TEXT NOT NULL CHECK(reason IN ('outcome_unknown','unauthorized','forbidden','identity')),
 paused_at INTEGER NOT NULL,
 PRIMARY KEY(bot_user_id, guild_id)
);
-- Who wrote a notice's message: an opaque user ID, as the ledger above names a member. It lets a
-- member's pending notices be retired when a role change for them is reserved, and keeps one that is
-- committed or adopted while it is under way from being delivered. NULL for a notice that has no single
-- author (a discovery of a thread).
ALTER TABLE discord_notices ADD COLUMN author_id TEXT;
