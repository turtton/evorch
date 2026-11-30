-- `runs_of_thread` walks the usage ledger's parent links one distinct child run at a
-- time (`MIN(run_id) ... run_id > ?`), so the parent index carries the child run.
-- The ledger holds a row per request, and a delegated run issues many.
DROP INDEX idx_usage_requests_parent;
CREATE INDEX idx_usage_requests_parent ON usage_requests(parent_run_id, run_id);
