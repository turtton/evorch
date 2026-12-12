-- A link can now come from a `gh pr create` the thread ran itself (`origin = 'automatic'`), and
-- such a link records the run and the call it was made from (`source_run_id`, `source_call_id`).
-- The origin CHECK of `thread_pull_requests` is wider, which SQLite only allows by rebuilding the
-- table. Nothing refers to the table by a foreign key; its rows are parked in a plain table, the
-- table is rebuilt, and the rows come back with their link ids. The sequence of the link ids is
-- kept (it may be above the largest id: retention deletes rows), and the triggers and indexes are
-- created only after the rows are back, so the tombstone fence cannot refuse a restored row.
-- The rule of an automatic link is in the CHECKs: it names its call, and a run is never named
-- without a call.
CREATE TABLE v117_links AS SELECT link_id,thread_id,provider,host,repository,number,origin,parent_link_id,created_at_ns,link_revision,superseded_at_ns,end_reason,end_revision,local_head_sha,local_head_observed_at_ns FROM thread_pull_requests;
CREATE TABLE v117_seq AS SELECT seq FROM sqlite_sequence WHERE name='thread_pull_requests';
DROP TABLE thread_pull_requests;
CREATE TABLE thread_pull_requests (
    link_id INTEGER PRIMARY KEY AUTOINCREMENT,
    thread_id TEXT NOT NULL,
    provider TEXT NOT NULL CHECK (provider IN ('github')),
    host TEXT NOT NULL CHECK (host = 'github.com'),
    repository TEXT NOT NULL CHECK (instr(repository, '/') > 1),
    number INTEGER NOT NULL CHECK (number >= 1),
    origin TEXT NOT NULL CHECK (origin IN ('explicit', 'inherited', 'automatic')),
    parent_link_id INTEGER,
    created_at_ns INTEGER NOT NULL,
    link_revision INTEGER NOT NULL CHECK (link_revision >= 1),
    superseded_at_ns INTEGER,
    end_reason TEXT CHECK (end_reason IN ('relinked', 'unlinked')),
    end_revision INTEGER CHECK (end_revision > link_revision),
    local_head_sha TEXT,
    local_head_observed_at_ns INTEGER
        CHECK ((local_head_sha IS NULL) = (local_head_observed_at_ns IS NULL)),
    source_run_id TEXT,
    source_call_id TEXT,
    CHECK ((superseded_at_ns IS NULL) = (end_reason IS NULL)),
    CHECK ((superseded_at_ns IS NULL) = (end_revision IS NULL)),
    CHECK ((origin = 'inherited') = (parent_link_id IS NOT NULL)),
    CHECK ((origin = 'automatic') = (source_call_id IS NOT NULL)),
    CHECK ((source_run_id IS NULL) = (source_call_id IS NULL)),
    UNIQUE (thread_id, link_revision)
);
INSERT INTO thread_pull_requests(link_id,thread_id,provider,host,repository,number,origin,parent_link_id,created_at_ns,link_revision,superseded_at_ns,end_reason,end_revision,local_head_sha,local_head_observed_at_ns)
    SELECT link_id,thread_id,provider,host,repository,number,origin,parent_link_id,created_at_ns,link_revision,superseded_at_ns,end_reason,end_revision,local_head_sha,local_head_observed_at_ns FROM v117_links ORDER BY link_id;
UPDATE sqlite_sequence SET seq = MAX(seq, (SELECT seq FROM v117_seq)) WHERE name='thread_pull_requests' AND EXISTS (SELECT 1 FROM v117_seq);
INSERT INTO sqlite_sequence(name,seq) SELECT 'thread_pull_requests', seq FROM v117_seq
    WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name='thread_pull_requests');
DROP TABLE v117_links;
DROP TABLE v117_seq;
CREATE UNIQUE INDEX idx_thread_pull_requests_active_key
    ON thread_pull_requests(thread_id, provider, host, repository, number)
    WHERE superseded_at_ns IS NULL;
CREATE INDEX idx_thread_pull_requests_key
    ON thread_pull_requests(provider, host, repository, number);
-- A link keeps its identity (its source included); it can only be ended, once.
CREATE TRIGGER thread_pull_requests_immutable BEFORE UPDATE ON thread_pull_requests
WHEN OLD.superseded_at_ns IS NOT NULL
    OR NEW.link_id <> OLD.link_id OR NEW.thread_id <> OLD.thread_id
    OR NEW.provider <> OLD.provider OR NEW.host <> OLD.host
    OR NEW.repository <> OLD.repository OR NEW.number <> OLD.number
    OR NEW.origin <> OLD.origin OR NEW.parent_link_id IS NOT OLD.parent_link_id
    OR NEW.source_run_id IS NOT OLD.source_run_id OR NEW.source_call_id IS NOT OLD.source_call_id
    OR NEW.created_at_ns <> OLD.created_at_ns OR NEW.link_revision <> OLD.link_revision
BEGIN SELECT RAISE(ABORT, 'a pull request link keeps its identity and is ended once'); END;
CREATE TRIGGER fence_thread_pull_requests_insert BEFORE INSERT ON thread_pull_requests
WHEN NEW.thread_id IN (SELECT thread_id FROM thread_tombstones)
    OR (NEW.source_run_id IS NOT NULL AND NEW.source_run_id IN (SELECT run_id FROM run_tombstones))
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER fence_thread_pull_requests_update BEFORE UPDATE ON thread_pull_requests
WHEN NEW.thread_id IN (SELECT thread_id FROM thread_tombstones)
BEGIN SELECT RAISE(ABORT, 'run or thread is tombstoned'); END;
CREATE TRIGGER pr_policy_link_ended AFTER UPDATE OF superseded_at_ns ON thread_pull_requests
WHEN NEW.superseded_at_ns IS NOT NULL AND OLD.superseded_at_ns IS NULL
BEGIN
 UPDATE pr_auto_fix_state SET enabled=0,stop_reason='unlinked',policy_revision=policy_revision+1,destination_thread_id=NULL,link_revision=NULL WHERE destination_thread_id=NEW.thread_id AND pr_key=json_array(NEW.provider,NEW.host,NEW.repository,NEW.number);
 UPDATE pr_notices SET phase='cancelled',payload=NULL WHERE destination_thread_id=NEW.thread_id AND pr_key=json_array(NEW.provider,NEW.host,NEW.repository,NEW.number) AND phase IN ('reserved','ready');
 UPDATE lane_notifications SET state='obsolete' WHERE destination_thread_id=NEW.thread_id AND source_kind='pull_request_checks_failed' AND pr_key=json_array(NEW.provider,NEW.host,NEW.repository,NEW.number) AND receipt_prompt_id IS NULL;
END;
