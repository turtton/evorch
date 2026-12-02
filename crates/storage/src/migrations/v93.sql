-- A run's state transitions by run, for the wall time a usage query adds up. The
-- `(kind, subkind, id)` index walks every run's transitions and `(run_id, id)` every event of
-- one run, so neither reads one run's transitions alone. The partial index holds only these rows.
CREATE INDEX idx_events_state_changed_by_run ON events(run_id, id) WHERE kind = 'Lifecycle' AND subkind = 'AgentRunStateChanged';
