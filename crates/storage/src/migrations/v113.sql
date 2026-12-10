-- Where the message of a candidate was shown to the intake that proposed it (ADR 0049 §7): the tool
-- call and the position in its result, and the opaque reference the result carried. The lead is
-- told only this place, to read the result itself; no body, name or Discord ID is kept here. The
-- row goes with the candidate's post when the candidate is retired.
CREATE TABLE discord_candidate_sources (
 candidate_id TEXT PRIMARY KEY,
 call_id TEXT NOT NULL,
 result_ordinal INTEGER NOT NULL CHECK(result_ordinal >= 0),
 result_block INTEGER NOT NULL CHECK(result_block >= 0),
 element INTEGER NOT NULL CHECK(element >= 0),
 match_ref TEXT NOT NULL
);
