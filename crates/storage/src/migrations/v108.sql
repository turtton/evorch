-- apply_migrations supplies the transaction and user_version guard.
-- Public threads of a source (ADR 0049 §3). A source that discovers the public threads of its
-- parent channel records, with its connection, the time before which a thread cannot be a new one
-- (the newest Discord time it knew when discovery began). NULL: discovery has not begun under the
-- current connection; a new connection starts it over together with the rest of the position.
ALTER TABLE discord_scan_state ADD COLUMN thread_floor_ms INTEGER;
-- A thread the host has judged once (announced to the agent, or judged not to be announced) and
-- the evorch-side subscription to it. A row is "known": a thread with a row is never announced
-- again, whatever Discord does to it (archive, unarchive, a restart). `state`:
--   announced: its one discovery notice was committed with this row;
--   quiet: judged under `policy` and not announced (an ignored, blocked or bot origin);
--   known: first met through a subscription;
--   gone: Discord no longer has it, or no longer lets the bot read it.
-- `subscribed` is the owner-side delivery wish (never a Discord join); `subscription` counts every
-- change of it, so a reference issued under an earlier subscription never opens again. `cursor` is
-- the newest message of the thread already accounted for: a subscription starts at the newest
-- message the thread had when it began.
CREATE TABLE discord_threads (
 channel_id TEXT NOT NULL,
 thread_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 policy INTEGER NOT NULL CHECK(policy >= 1),
 destination_thread_id TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('announced','quiet','known','gone')),
 subscribed INTEGER NOT NULL DEFAULT 0 CHECK(subscribed IN (0,1)),
 subscription INTEGER NOT NULL DEFAULT 0 CHECK(subscription >= 0),
 cursor_message_id TEXT,
 PRIMARY KEY(channel_id, thread_id)
);
CREATE INDEX discord_threads_thread ON discord_threads(destination_thread_id);
CREATE TRIGGER fence_discord_threads_insert BEFORE INSERT ON discord_threads
WHEN NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_discord_threads_update BEFORE UPDATE ON discord_threads
WHEN NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
-- What a notice of a thread carries besides the opaque IDs: its kind, the thread it is about and,
-- for a discovery, the thread's safe title, its creator's highest role name and the references
-- the host issued for it. A notice of a channel message is `message` with no thread.
ALTER TABLE discord_notices ADD COLUMN kind TEXT NOT NULL DEFAULT 'message' CHECK(kind IN ('message','thread_discovered'));
ALTER TABLE discord_notices ADD COLUMN thread_id TEXT;
ALTER TABLE discord_notices ADD COLUMN thread_title TEXT;
ALTER TABLE discord_notices ADD COLUMN creator_role TEXT;
ALTER TABLE discord_notices ADD COLUMN source_ref TEXT;
ALTER TABLE discord_notices ADD COLUMN thread_ref TEXT;
