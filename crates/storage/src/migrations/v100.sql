-- Discord new-message notices (ADR 0047 §2). Opaque IDs and flags only: no message text,
-- author, attachment or channel name is ever stored here.
CREATE TABLE discord_scan_state (
 channel_id TEXT PRIMARY KEY,
 destination_thread_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 -- The policy version the channel was last committed under; an older scanner cannot move it back.
 policy INTEGER NOT NULL CHECK(policy >= 1),
 -- The baseline was taken, so an empty channel is told apart from an unscanned one.
 initialized INTEGER NOT NULL DEFAULT 0 CHECK(initialized IN (0,1)),
 -- Newest message of a sweep whose every page was committed.
 cursor_message_id TEXT,
 -- A sweep in progress: its fixed upper bound and the next page's `before`.
 scan_upper_message_id TEXT,
 scan_before_message_id TEXT,
 sync_incomplete INTEGER NOT NULL DEFAULT 0 CHECK(sync_incomplete IN (0,1)),
 -- Notice batches adopted since the owner last acted; only the owner resets it.
 unattended_batches INTEGER NOT NULL DEFAULT 0 CHECK(unattended_batches >= 0),
 CHECK(initialized = 1 OR (cursor_message_id IS NULL AND scan_upper_message_id IS NULL AND scan_before_message_id IS NULL)),
 CHECK(scan_before_message_id IS NULL OR scan_upper_message_id IS NOT NULL)
);
CREATE TABLE discord_notices (
 notification_id TEXT PRIMARY KEY,
 channel_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 policy INTEGER NOT NULL CHECK(policy >= 1),
 message_id TEXT NOT NULL,
 standing TEXT NOT NULL CHECK(standing IN ('general','owner')),
 direct_mention INTEGER NOT NULL CHECK(direct_mention IN (0,1)),
 destination_thread_id TEXT NOT NULL,
 state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','adopted','obsolete')),
 receipt_prompt_id TEXT UNIQUE,
 CHECK((state = 'adopted') = (receipt_prompt_id IS NOT NULL)),
 UNIQUE(channel_id, generation, message_id)
);
CREATE INDEX discord_notices_pending ON discord_notices(destination_thread_id, state, generation, policy);
CREATE INDEX discord_notices_thread ON discord_notices(destination_thread_id);
CREATE INDEX discord_scan_state_thread ON discord_scan_state(destination_thread_id);
CREATE TRIGGER fence_discord_notices_insert BEFORE INSERT ON discord_notices
WHEN NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_discord_notices_update BEFORE UPDATE ON discord_notices
WHEN NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_discord_scan_state_insert BEFORE INSERT ON discord_scan_state
WHEN NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_discord_scan_state_update BEFORE UPDATE ON discord_scan_state
WHEN NEW.destination_thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
