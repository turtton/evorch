-- Work candidates of a Discord intake (ADR 0049 §7). A candidate is one human message the intake
-- proposed to the lead the owner chose; the lead records one of three words for it and the word is
-- kept for the intake. Nothing here is the body, a summary, a display name or a token. The ledger
-- is reachable only from the host's internal contract until the owner can set a lead (P6): nothing
-- reads or writes it from a setting, a tool or a client.
--
-- The lead the owner chose for one intake, and the revision of that choice. Any change of the lead
-- (to another, to none) is a new revision; a candidate belongs to the revision it was proposed under
-- and never to a later one, so choosing A, B and A again does not bring back what was proposed to A.
CREATE TABLE discord_candidate_routes (
 project_key TEXT NOT NULL,
 service TEXT NOT NULL CHECK(service = 'discord'),
 intake_thread TEXT NOT NULL,
 lead_thread TEXT,
 revision INTEGER NOT NULL CHECK(revision >= 1),
 PRIMARY KEY(project_key, service, intake_thread)
);
-- One candidate. `candidate_id` is opaque and in its own name space; the Discord message it stands
-- for is in `discord_candidate_posts`, apart. queued: waits for the lead. reserved: a room of the
-- lead's unattended presentations was taken, before the lead is woken. delivered: the lead took it
-- (see `discord_candidate_receipts`). retired: it will never be delivered (the lead was changed,
-- the author is held quiet, or the row could not be read).
CREATE TABLE discord_candidates (
 seq INTEGER PRIMARY KEY AUTOINCREMENT,
 candidate_id TEXT NOT NULL UNIQUE,
 project_key TEXT NOT NULL,
 service TEXT NOT NULL CHECK(service = 'discord'),
 intake_thread TEXT NOT NULL,
 -- The run of the intake that proposed it: the only run its outcomes are shown to.
 intake_run_id TEXT NOT NULL,
 route_revision INTEGER NOT NULL CHECK(route_revision >= 1),
 lead_thread TEXT NOT NULL,
 state TEXT NOT NULL DEFAULT 'queued' CHECK(state IN ('queued','reserved','delivered','retired')),
 -- The unattended epoch the reservation was made in, and the core that made it: a reservation of
 -- another core is a crash between the reservation and the lead taking the candidate.
 reserved_epoch INTEGER,
 reserved_core TEXT,
 -- A candidate whose reservation ended in the dark is not offered again before the owner next acts
 -- on the lead: it holds until the epoch is past this one.
 held_epoch INTEGER,
 -- What the lead last recorded. NULL until it records one.
 outcome TEXT CHECK(outcome IS NULL OR outcome IN ('accepted','declined','completed')),
 enqueued_at INTEGER NOT NULL,
 CHECK((state = 'reserved') = (reserved_core IS NOT NULL))
);
CREATE INDEX discord_candidates_waiting ON discord_candidates(project_key, state, seq);
CREATE INDEX discord_candidates_intake ON discord_candidates(intake_thread, state);
-- Where a candidate came from, as opaque Discord IDs: kept only for the host's own look at the
-- message again, never shown to the lead or put into a notice. `thread_id` is '' for a message of the
-- registered parent. The row goes when the candidate is retired. A message has one live candidate.
CREATE TABLE discord_candidate_posts (
 candidate_id TEXT PRIMARY KEY,
 intake_thread TEXT NOT NULL,
 guild_id TEXT NOT NULL,
 channel_id TEXT NOT NULL,
 thread_id TEXT NOT NULL,
 message_id TEXT NOT NULL,
 author_id TEXT NOT NULL,
 generation INTEGER NOT NULL CHECK(generation >= 1),
 policy INTEGER NOT NULL CHECK(policy >= 1),
 subscription INTEGER NOT NULL CHECK(subscription >= 0),
 UNIQUE(intake_thread, guild_id, channel_id, thread_id, message_id)
);
-- The lead run that took a candidate into its history. It is the lead's only warrant for recording
-- an outcome: the same run, still the one the route names.
CREATE TABLE discord_candidate_receipts (
 candidate_id TEXT PRIMARY KEY,
 lead_thread TEXT NOT NULL,
 lead_run_id TEXT NOT NULL,
 received_at INTEGER NOT NULL
);
-- What the lead recorded, one row per word (at most two for a candidate: accepted, then a final
-- one), kept for the intake until its run takes it. `delivered_at` is the receipt of that: set once.
CREATE TABLE discord_candidate_outcomes (
 candidate_id TEXT NOT NULL,
 outcome TEXT NOT NULL CHECK(outcome IN ('accepted','declined','completed')),
 recorded_at INTEGER NOT NULL,
 delivered_at INTEGER,
 delivered_run_id TEXT,
 PRIMARY KEY(candidate_id, outcome),
 CHECK((delivered_at IS NULL) = (delivered_run_id IS NULL))
);
-- The lead side's unattended room of a project: candidates shown to leads since the owner last
-- acted on one. `epoch` moves when the owner does.
CREATE TABLE discord_candidate_budget (
 project_key TEXT PRIMARY KEY,
 epoch INTEGER NOT NULL DEFAULT 1 CHECK(epoch >= 1),
 presented INTEGER NOT NULL DEFAULT 0 CHECK(presented >= 0)
);
