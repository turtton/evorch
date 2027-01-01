-- apply_migrations supplies the transaction and user_version guard.
-- GitHub candidates: the route of each binding to its lead, the candidates the intake proposed,
-- the receipts of the lead runs that took them and the lead's unattended budget.
-- No build writes a row yet: the GitHub intake is not enabled. The only free text is the
-- intake's summary, which exists only while the candidate waits for its lead.

-- The lead a binding's candidates go to, and the revision it was set under. A NULL lead is "no
-- lead". Revisions come from `github_intake_state.last_revision`, so none is issued twice.
CREATE TABLE github_candidate_routes (
 binding_key TEXT PRIMARY KEY NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 lead_thread TEXT CHECK(lead_thread IS NULL OR (typeof(lead_thread) = 'text' AND length(lead_thread) > 0)),
 route_revision INTEGER NOT NULL CHECK(typeof(route_revision) = 'integer' AND route_revision > 0)
);
CREATE TABLE github_candidates (
 seq INTEGER PRIMARY KEY,
 candidate_id TEXT NOT NULL UNIQUE CHECK(typeof(candidate_id) = 'text'),
 binding_key TEXT NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 project_key TEXT NOT NULL CHECK(typeof(project_key) = 'text' AND length(project_key) > 0),
 intake_thread TEXT NOT NULL CHECK(typeof(intake_thread) = 'text' AND length(intake_thread) > 0),
 intake_run_id TEXT NOT NULL CHECK(typeof(intake_run_id) = 'text' AND length(intake_run_id) > 0),
 generation INTEGER NOT NULL CHECK(typeof(generation) = 'integer' AND generation > 0),
 route_revision INTEGER NOT NULL CHECK(typeof(route_revision) = 'integer' AND route_revision > 0),
 lead_thread TEXT NOT NULL CHECK(typeof(lead_thread) = 'text' AND length(lead_thread) > 0),
 repo TEXT NOT NULL CHECK(typeof(repo) = 'text' AND length(repo) > 0 AND repo = lower(repo)),
 kind TEXT NOT NULL CHECK(kind IN ('issue','pull_request','discussion')),
 number INTEGER NOT NULL CHECK(typeof(number) = 'integer' AND number BETWEEN 1 AND 2147483647),
 author_login TEXT CHECK(author_login IS NULL OR typeof(author_login) = 'text'),
 summary TEXT CHECK(summary IS NULL OR (typeof(summary) = 'text' AND length(summary) <= 400)),
 state TEXT NOT NULL CHECK(state IN ('queued','reserved','delivered','retired')),
 held_epoch INTEGER CHECK(held_epoch IS NULL OR (typeof(held_epoch) = 'integer' AND held_epoch > 0)),
 reserved_epoch INTEGER CHECK(reserved_epoch IS NULL
   OR (typeof(reserved_epoch) = 'integer' AND reserved_epoch > 0)),
 reserved_core TEXT CHECK(reserved_core IS NULL OR typeof(reserved_core) = 'text'),
 outcome TEXT CHECK(outcome IS NULL OR outcome IN ('accepted','declined','completed')),
 enqueued_at_ns INTEGER NOT NULL CHECK(typeof(enqueued_at_ns) = 'integer'),
 state_at_ns INTEGER NOT NULL CHECK(typeof(state_at_ns) = 'integer'),
 CHECK((state = 'reserved') = (reserved_core IS NOT NULL)),
 CHECK((state = 'reserved') = (reserved_epoch IS NOT NULL)),
 CHECK(summary IS NULL OR state IN ('queued','reserved')),
 CHECK(outcome IS NULL OR state IN ('delivered','retired'))
);
CREATE INDEX github_candidates_binding ON github_candidates(binding_key, state, seq);
CREATE INDEX github_candidates_lead ON github_candidates(lead_thread, state, seq);
CREATE INDEX github_candidates_thread ON github_candidates(intake_thread);
-- One live candidate per item of a binding generation.
CREATE UNIQUE INDEX github_candidates_item
 ON github_candidates(binding_key, generation, repo, kind, number) WHERE state != 'retired';
-- Only the insert is fenced: a bulk retirement must never abort an observation, so every
-- UPDATE excludes deleted threads itself.
CREATE TRIGGER fence_github_candidates_insert BEFORE INSERT ON github_candidates
WHEN NEW.intake_thread IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
-- Which lead run took a candidate, and under which route and generation. Append-only.
CREATE TABLE github_candidate_receipts (
 candidate_id TEXT NOT NULL CHECK(typeof(candidate_id) = 'text'),
 lead_thread TEXT NOT NULL CHECK(typeof(lead_thread) = 'text' AND length(lead_thread) > 0),
 lead_run_id TEXT NOT NULL CHECK(typeof(lead_run_id) = 'text' AND length(lead_run_id) > 0),
 route_revision INTEGER NOT NULL CHECK(typeof(route_revision) = 'integer' AND route_revision > 0),
 generation INTEGER NOT NULL CHECK(typeof(generation) = 'integer' AND generation > 0),
 received_at_ns INTEGER NOT NULL CHECK(typeof(received_at_ns) = 'integer'),
 PRIMARY KEY (candidate_id, lead_run_id)
);
CREATE INDEX github_candidate_receipts_run ON github_candidate_receipts(lead_run_id);
CREATE TRIGGER github_candidate_receipts_kept BEFORE UPDATE ON github_candidate_receipts
BEGIN SELECT RAISE(ABORT, 'github candidate receipts are append-only'); END;
-- The unattended presentations of a binding's candidates since its lead's owner last acted.
CREATE TABLE github_candidate_budget (
 binding_key TEXT PRIMARY KEY NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 epoch INTEGER NOT NULL CHECK(typeof(epoch) = 'integer' AND epoch >= 1),
 presented INTEGER NOT NULL CHECK(typeof(presented) = 'integer' AND presented >= 0)
);
