-- apply_migrations supplies the transaction and user_version guard.
-- GitHub intake polling: the poll state, the body-less notices and the wake budget.
-- No build writes a row yet: the GitHub intake is not enabled. Only host facts are stored:
-- no title, body, comment, author name or URL. `author_login` is used to judge the
-- binding's `ignore` and `blocked` lists and is never delivered.

-- One row per binding. The round token: at most one delivery is adopted per polling round.
CREATE TABLE github_poll_state (
 binding_key TEXT PRIMARY KEY NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 round_seq INTEGER NOT NULL CHECK(typeof(round_seq) = 'integer' AND round_seq >= 0),
 delivered_round_seq INTEGER NOT NULL CHECK(typeof(delivered_round_seq) = 'integer' AND delivered_round_seq >= 0),
 rotation INTEGER NOT NULL CHECK(typeof(rotation) = 'integer' AND rotation >= 0),
 CHECK(delivered_round_seq <= round_seq)
);
-- A row exists only after the baseline; a NULL cursor means the repo was empty then.
CREATE TABLE github_scan_state (
 binding_key TEXT NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 repo TEXT NOT NULL CHECK(typeof(repo) = 'text' AND length(repo) > 0 AND repo = lower(repo)),
 kind TEXT NOT NULL CHECK(kind IN ('issue','pull_request','discussion')),
 cursor TEXT CHECK(cursor IS NULL OR (typeof(cursor) = 'text' AND length(cursor) BETWEEN 1 AND 256
                   AND cursor NOT GLOB '*[^A-Za-z0-9+/=_-]*')),
 PRIMARY KEY (binding_key, repo, kind)
);
CREATE TABLE github_notices (
 seq INTEGER PRIMARY KEY,
 notice_id TEXT NOT NULL UNIQUE CHECK(typeof(notice_id) = 'text'),
 binding_key TEXT NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 intake_thread TEXT NOT NULL CHECK(typeof(intake_thread) = 'text' AND length(intake_thread) > 0),
 generation INTEGER NOT NULL CHECK(typeof(generation) = 'integer' AND generation > 0),
 repo TEXT NOT NULL CHECK(typeof(repo) = 'text' AND length(repo) > 0 AND repo = lower(repo)),
 kind TEXT NOT NULL CHECK(kind IN ('issue','pull_request','discussion')),
 number INTEGER NOT NULL CHECK(typeof(number) = 'integer' AND number BETWEEN 1 AND 2147483647),
 created_at TEXT CHECK(created_at IS NULL OR typeof(created_at) = 'text'),
 author_login TEXT CHECK(author_login IS NULL OR typeof(author_login) = 'text'),
 state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','adopted','obsolete')),
 -- Not UNIQUE: tied to the row's own notice ID, so a damaged row of one binding cannot
 -- occupy another binding's receipt. `host_input_receipts.prompt_id` keeps receipts unique.
 receipt_prompt_id TEXT,
 state_at_ns INTEGER NOT NULL CHECK(typeof(state_at_ns) = 'integer'),
 CHECK((state = 'adopted') = (receipt_prompt_id IS NOT NULL)),
 CHECK(receipt_prompt_id IS NULL OR receipt_prompt_id = 'github-notice:' || notice_id)
);
CREATE INDEX github_notices_binding ON github_notices(binding_key, state, seq);
CREATE INDEX github_notices_thread ON github_notices(intake_thread);
CREATE TRIGGER fence_github_notices_insert BEFORE INSERT ON github_notices
WHEN NEW.intake_thread IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_github_notices_update BEFORE UPDATE ON github_notices
WHEN NEW.intake_thread IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
-- One row per claim, never returned. A NULL binding is unattributed and counts for all.
CREATE TABLE github_wake_slots (
 claim_id TEXT PRIMARY KEY NOT NULL CHECK(typeof(claim_id) = 'text'),
 binding_key TEXT CHECK(binding_key IS NULL OR (typeof(binding_key) = 'text' AND length(binding_key) > 0)),
 run_id TEXT NOT NULL CHECK(typeof(run_id) = 'text'),
 round_seq INTEGER NOT NULL CHECK(typeof(round_seq) = 'integer' AND round_seq >= 0),
 claimed_at_ns INTEGER NOT NULL CHECK(typeof(claimed_at_ns) = 'integer' AND claimed_at_ns > 0)
);
CREATE INDEX github_wake_slots_claimed ON github_wake_slots(claimed_at_ns);
