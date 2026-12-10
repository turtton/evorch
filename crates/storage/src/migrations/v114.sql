-- Core federation, cluster side (ADR 0050). A federated lane is led by a per-peer proxy that
-- is never a thread. Every notice for that lead is one immutable row of an append-only journal
-- written in the transaction of its source write; operations a peer sends are recorded with
-- their results in the transaction of their effect.
CREATE TABLE federation_state (
 id INTEGER PRIMARY KEY CHECK(id = 1),
 instance_id TEXT NOT NULL CHECK(length(instance_id) >= 16)
);
INSERT INTO federation_state(id, instance_id) VALUES (1, lower(hex(randomblob(16))));

CREATE TABLE federation_peers (
 peer_id TEXT PRIMARY KEY,
 proxy_thread_id TEXT NOT NULL UNIQUE,
 registered_at_ns INTEGER NOT NULL
);

-- One relationship per federated lane. `ended` is final and names the terminal journal row.
CREATE TABLE federation_lanes (
 remote_lane_id TEXT PRIMARY KEY,
 peer_id TEXT NOT NULL REFERENCES federation_peers(peer_id),
 local_lane_id TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('active','ended')),
 terminal_seq INTEGER,
 CHECK((state = 'active') = (terminal_seq IS NULL)),
 UNIQUE(peer_id, local_lane_id)
);

CREATE TABLE federation_journal (
 peer_id TEXT NOT NULL REFERENCES federation_peers(peer_id),
 seq INTEGER NOT NULL CHECK(seq >= 1),
 notice_id TEXT NOT NULL,
 remote_lane_id TEXT NOT NULL,
 local_lane_id TEXT NOT NULL,
 kind TEXT NOT NULL,
 terminal INTEGER NOT NULL CHECK(terminal IN (0, 1)),
 body_json TEXT NOT NULL,
 body_sha256 TEXT NOT NULL,
 created_at_ns INTEGER NOT NULL,
 PRIMARY KEY(peer_id, seq),
 UNIQUE(peer_id, notice_id)
) WITHOUT ROWID;
CREATE INDEX federation_journal_lane ON federation_journal(peer_id, remote_lane_id) WHERE terminal = 1;

CREATE TRIGGER federation_journal_no_update BEFORE UPDATE ON federation_journal
BEGIN SELECT RAISE(ABORT, 'federation_journal is append-only'); END;
CREATE TRIGGER federation_journal_no_delete BEFORE DELETE ON federation_journal
BEGIN SELECT RAISE(ABORT, 'federation_journal is append-only'); END;
CREATE TRIGGER federation_journal_contiguous BEFORE INSERT ON federation_journal
WHEN NEW.seq <> COALESCE((SELECT MAX(seq) FROM federation_journal WHERE peer_id = NEW.peer_id), 0) + 1
BEGIN SELECT RAISE(ABORT, 'federation_journal sequence must be contiguous'); END;
-- INSERT OR REPLACE deletes a conflicting row without firing the DELETE trigger.
CREATE TRIGGER federation_journal_no_replace BEFORE INSERT ON federation_journal
WHEN EXISTS(SELECT 1 FROM federation_journal t WHERE t.peer_id = NEW.peer_id AND (t.notice_id = NEW.notice_id OR t.seq = NEW.seq))
BEGIN SELECT RAISE(ABORT, 'federation_journal rows are never replaced'); END;
CREATE TRIGGER federation_journal_after_terminal BEFORE INSERT ON federation_journal
WHEN EXISTS(SELECT 1 FROM federation_journal t WHERE t.peer_id = NEW.peer_id AND t.remote_lane_id = NEW.remote_lane_id AND t.terminal = 1)
BEGIN SELECT RAISE(ABORT, 'nothing follows a terminal federation_journal row'); END;

CREATE TABLE federation_ops (
 peer_id TEXT NOT NULL REFERENCES federation_peers(peer_id),
 op_id TEXT NOT NULL,
 request_hash TEXT NOT NULL,
 result_json TEXT NOT NULL,
 created_at_ns INTEGER NOT NULL,
 PRIMARY KEY(peer_id, op_id)
) WITHOUT ROWID;
CREATE TRIGGER federation_ops_no_replace BEFORE INSERT ON federation_ops
WHEN EXISTS(SELECT 1 FROM federation_ops t WHERE t.peer_id = NEW.peer_id AND t.op_id = NEW.op_id)
BEGIN SELECT RAISE(ABORT, 'federation_ops rows are never replaced'); END;
CREATE TRIGGER federation_ops_no_update BEFORE UPDATE ON federation_ops
BEGIN SELECT RAISE(ABORT, 'federation_ops is append-only'); END;
CREATE TRIGGER federation_ops_no_delete BEFORE DELETE ON federation_ops
BEGIN SELECT RAISE(ABORT, 'federation_ops is append-only'); END;
