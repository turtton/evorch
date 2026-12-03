-- Every successful compaction is a transcript row that carries its summary and the facts of
-- the operation, not only a manual or idle one with no text. The rows come from the
-- compaction events the index already watches, so only the reducer version changes: rebuild
-- the events-only index under it. Source events and tables stay unchanged.
UPDATE history_run_state SET phase=0,
 source=CASE WHEN source < 9223372036854775807 THEN source + 1 END,
 generation=CASE WHEN generation < 9223372036854775807 THEN generation + 1 END;
UPDATE history_control SET reducer_version=8,
 generation=CASE WHEN generation < 9223372036854775807 THEN generation + 1 END WHERE id=1;
