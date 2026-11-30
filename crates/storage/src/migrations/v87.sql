-- `runs_of_thread` walks the usage ledger's parent links one distinct child run at a
-- time (`MIN(run_id) ... run_id > ?`), which needs the child run in the index. The
-- ledger holds a row per request, and a delegated run issues many. The existing
-- (parent_run_id) index stays: retention pages the same rows by rowid through it.
CREATE INDEX idx_usage_requests_parent_run ON usage_requests(parent_run_id, run_id);
