-- apply_migrations supplies the transaction and user_version guard.
-- The GitHub intake's inbox: what a lead answered about a candidate, and the host fact that a
-- binding's lead changed, waiting for the intake. No build writes a row yet: the GitHub intake
-- is not enabled. The only free text is the lead's redacted instruction, which exists only
-- while the item is pending. It has no length limit here: redaction can make it longer than
-- the input that was limited.
CREATE TABLE github_intake_inbox (
 seq INTEGER PRIMARY KEY,
 item_id TEXT NOT NULL UNIQUE CHECK(typeof(item_id) = 'text'),
 binding_key TEXT NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 intake_thread TEXT NOT NULL CHECK(typeof(intake_thread) = 'text' AND length(intake_thread) > 0),
 generation INTEGER NOT NULL CHECK(typeof(generation) = 'integer' AND generation > 0),
 kind TEXT NOT NULL CHECK(kind IN ('state','instruction','route_changed')),
 candidate_id TEXT CHECK(candidate_id IS NULL OR typeof(candidate_id) = 'text'),
 route_revision INTEGER NOT NULL CHECK(typeof(route_revision) = 'integer' AND route_revision > 0),
 word TEXT CHECK(word IS NULL OR word IN ('accepted','declined','completed')),
 text TEXT CHECK(text IS NULL OR typeof(text) = 'text'),
 lead_set INTEGER CHECK(lead_set IS NULL OR lead_set IN (0, 1)),
 lead_run_id TEXT CHECK(lead_run_id IS NULL OR typeof(lead_run_id) = 'text'),
 state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending','delivered','obsolete')),
 receipt_prompt_id TEXT,
 created_at_ns INTEGER NOT NULL CHECK(typeof(created_at_ns) = 'integer'),
 state_at_ns INTEGER NOT NULL CHECK(typeof(state_at_ns) = 'integer'),
 CHECK((kind = 'route_changed') = (candidate_id IS NULL)),
 CHECK((kind = 'route_changed') = (lead_set IS NOT NULL)),
 CHECK((kind = 'route_changed') = (lead_run_id IS NULL)),
 CHECK((kind = 'state') = (word IS NOT NULL)),
 CHECK((kind = 'instruction' AND state = 'pending') = (text IS NOT NULL)),
 CHECK((state = 'delivered') = (receipt_prompt_id IS NOT NULL)),
 CHECK(receipt_prompt_id IS NULL OR receipt_prompt_id = 'github-inbox:' || item_id)
);
CREATE INDEX github_intake_inbox_binding ON github_intake_inbox(binding_key, state, seq);
CREATE INDEX github_intake_inbox_thread ON github_intake_inbox(intake_thread);
-- One state word of a candidate per binding; a damaged row cannot take another binding's.
CREATE UNIQUE INDEX github_intake_inbox_state
 ON github_intake_inbox(binding_key, generation, route_revision, candidate_id, word)
 WHERE kind = 'state';
-- Only the insert is fenced, as for candidates.
CREATE TRIGGER fence_github_intake_inbox_insert BEFORE INSERT ON github_intake_inbox
WHEN NEW.intake_thread IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
