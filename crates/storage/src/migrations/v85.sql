-- These fields are readable without interpreting a recovery payload. Legacy
-- rows deliberately retain NULL authority; they are never seal candidates.
ALTER TABLE restart_transactions ADD COLUMN purpose TEXT NOT NULL DEFAULT 'planned_exec'
 CHECK(purpose IN ('planned_exec', 'clean_stop'));
ALTER TABLE restart_transactions ADD COLUMN config_identity TEXT;
ALTER TABLE restart_transactions ADD COLUMN db_identity TEXT;
ALTER TABLE restart_transactions ADD COLUMN old_epoch INTEGER;
ALTER TABLE restart_transactions ADD COLUMN old_build TEXT;
ALTER TABLE restart_transactions ADD COLUMN handoff_version INTEGER;
ALTER TABLE restart_transactions ADD COLUMN snapshot_version INTEGER;
ALTER TABLE restart_transactions ADD COLUMN storage_version INTEGER;
ALTER TABLE restart_transactions ADD COLUMN successor_epoch INTEGER;
ALTER TABLE restart_transactions ADD COLUMN successor_build TEXT;
ALTER TABLE restart_transactions ADD COLUMN target_identity TEXT;
ALTER TABLE restart_transactions ADD COLUMN inventory_json TEXT;
ALTER TABLE restart_transactions ADD COLUMN inventory_digest TEXT;
ALTER TABLE restart_transactions ADD COLUMN seal_digest TEXT;
ALTER TABLE restart_transactions ADD COLUMN seal_revision INTEGER;
ALTER TABLE restart_transactions ADD COLUMN adopted_build TEXT;

CREATE TABLE restart_excluded_members (
 restart_id TEXT NOT NULL REFERENCES restart_transactions(restart_id),
 run_id TEXT NOT NULL, root_run_id TEXT NOT NULL,
 thread_id TEXT, lane_id TEXT, component_id TEXT NOT NULL, reason TEXT NOT NULL,
 PRIMARY KEY(restart_id, run_id)
);
INSERT OR IGNORE INTO retention_identity(id, db_id) VALUES (1, lower(hex(randomblob(16))));
