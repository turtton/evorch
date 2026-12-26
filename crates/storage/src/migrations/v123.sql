-- Text the runtime presented to a run (Message/InputPresented) is a transcript row, and the
-- initial prompt of a child, lane or hand-off run is no longer a user row. Watch the new event
-- with the same triggers as COMMITTED_SUBKINDS and rebuild the events-only index under the new
-- reducer version. Source events and tables stay unchanged.
DROP TRIGGER history_event_insert;
DROP TRIGGER history_event_update;
DROP TRIGGER history_event_delete;
CREATE TRIGGER history_event_insert AFTER INSERT ON events
WHEN NEW.run_id IS NOT NULL AND (NEW.kind = 'Message' AND NEW.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR NEW.kind = 'Lifecycle' AND NEW.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR NEW.kind = 'Tool' AND NEW.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR NEW.kind = 'Provider' AND NEW.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR NEW.kind = 'compaction' AND NEW.subkind = 'Compacted')
BEGIN
 INSERT INTO history_run_state(run_id,phase,source)
 SELECT NEW.run_id, CASE WHEN (SELECT MIN(id) FROM events WHERE run_id = NEW.run_id) > (SELECT migration_max FROM history_control WHERE id=1) THEN 2 ELSE 0 END, 1
 WHERE NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id=NEW.run_id)
 ON CONFLICT(run_id) DO UPDATE SET
 source=CASE WHEN source < 9223372036854775807 THEN source + 1 END,
 -- A scan can pass non-committed rows beyond the last reduced cut. Reusing
 -- one of those IDs must replay that tail, including when no cut exists yet.
 -- This changes only the existing committed INSERT write; non-committed
 -- appends still do not update run state.
 checkpoint=CASE WHEN NEW.id <= checkpoint THEN last_indexed_id ELSE checkpoint END,
 generation=CASE WHEN NEW.id <= last_indexed_id THEN CASE WHEN generation < 9223372036854775807 THEN generation + 1 END ELSE generation END,
 phase=CASE WHEN NEW.id <= last_indexed_id THEN 0 ELSE phase END;
END;
CREATE TRIGGER history_event_update AFTER UPDATE ON events
WHEN (OLD.kind = 'Message' AND OLD.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR OLD.kind = 'Lifecycle' AND OLD.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR OLD.kind = 'Tool' AND OLD.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR OLD.kind = 'Provider' AND OLD.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR OLD.kind = 'compaction' AND OLD.subkind = 'Compacted') OR (NEW.kind = 'Message' AND NEW.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR NEW.kind = 'Lifecycle' AND NEW.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR NEW.kind = 'Tool' AND NEW.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR NEW.kind = 'Provider' AND NEW.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR NEW.kind = 'compaction' AND NEW.subkind = 'Compacted')
BEGIN
 INSERT INTO history_run_state(run_id, source, generation) SELECT OLD.run_id, 1, 1 WHERE OLD.run_id IS NOT NULL AND (OLD.kind = 'Message' AND OLD.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR OLD.kind = 'Lifecycle' AND OLD.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR OLD.kind = 'Tool' AND OLD.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR OLD.kind = 'Provider' AND OLD.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR OLD.kind = 'compaction' AND OLD.subkind = 'Compacted') AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = OLD.run_id) ON CONFLICT(run_id) DO UPDATE SET source = CASE WHEN source < 9223372036854775807 THEN source + 1 END, generation = CASE WHEN generation < 9223372036854775807 THEN generation + 1 END, phase = 0;
 INSERT INTO history_run_state(run_id, source, generation) SELECT NEW.run_id, 1, 1 WHERE NEW.run_id IS NOT NULL AND (NEW.kind = 'Message' AND NEW.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR NEW.kind = 'Lifecycle' AND NEW.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR NEW.kind = 'Tool' AND NEW.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR NEW.kind = 'Provider' AND NEW.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR NEW.kind = 'compaction' AND NEW.subkind = 'Compacted') AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = NEW.run_id) ON CONFLICT(run_id) DO UPDATE SET source = CASE WHEN source < 9223372036854775807 THEN source + 1 END, generation = CASE WHEN generation < 9223372036854775807 THEN generation + 1 END, phase = 0;
END;
CREATE TRIGGER history_event_delete AFTER DELETE ON events
WHEN (OLD.kind = 'Message' AND OLD.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR OLD.kind = 'Lifecycle' AND OLD.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR OLD.kind = 'Tool' AND OLD.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR OLD.kind = 'Provider' AND OLD.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR OLD.kind = 'compaction' AND OLD.subkind = 'Compacted')
BEGIN
 INSERT INTO history_run_state(run_id, source, generation) SELECT OLD.run_id, 1, 1 WHERE OLD.run_id IS NOT NULL AND (OLD.kind = 'Message' AND OLD.subkind IN ('InputPresented','MessageCompleted','ReasoningCompleted','FinalResultPublished','MessagePart') OR OLD.kind = 'Lifecycle' AND OLD.subkind IN ('TaskPromptPublished','AgentRunStateChanged','TurnCompleted') OR OLD.kind = 'Tool' AND OLD.subkind IN ('ToolStarted','ToolCompleted','ArtifactsPresented') OR OLD.kind = 'Provider' AND OLD.subkind IN ('RequestFailed','CooldownStarted','FallbackTriggered') OR OLD.kind = 'compaction' AND OLD.subkind = 'Compacted') AND NOT EXISTS(SELECT 1 FROM run_tombstones WHERE run_id = OLD.run_id) ON CONFLICT(run_id) DO UPDATE SET source = CASE WHEN source < 9223372036854775807 THEN source + 1 END, generation = CASE WHEN generation < 9223372036854775807 THEN generation + 1 END, phase = 0;
END;
UPDATE history_run_state SET phase=0,
 source=CASE WHEN source < 9223372036854775807 THEN source + 1 END,
 generation=CASE WHEN generation < 9223372036854775807 THEN generation + 1 END;
UPDATE history_control SET reducer_version=9,
 generation=CASE WHEN generation < 9223372036854775807 THEN generation + 1 END WHERE id=1;
