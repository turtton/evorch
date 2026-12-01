-- Which leaf of a conversation's plan the runtime keeps in step with an observable source (a
-- delegated run; later a managed lane). Only identities live here: no plan text, brief or
-- report. A row is never deleted while its thread lives: a leaf whose tracking ended (the
-- model changed its state, moved or removed it, the plan was cleared or moved to another
-- thread) turns `released`, so a late notice or a retried bind for the same source cannot
-- bring the link back. The leaf's task ID is never reused, so a released row never points at
-- another task. No foreign key: the plan's task rows are rewritten as a whole on every
-- revision, so a cascade would be wrong; the links are reclaimed with the plan.
CREATE TABLE conversation_plan_links (
 source_kind TEXT NOT NULL CHECK(source_kind IN ('delegate','lane')),
 source_id TEXT NOT NULL CHECK(source_id <> ''),
 plan_id TEXT NOT NULL,
 task_id TEXT NOT NULL,
 owner_thread_id TEXT NOT NULL,
 parent_run_id TEXT,
 generation INTEGER NOT NULL DEFAULT 0 CHECK(generation >= 0),
 source_stamp INTEGER NOT NULL DEFAULT 0 CHECK(source_stamp >= 0),
 state TEXT NOT NULL DEFAULT 'active' CHECK(state IN ('active','released')),
 created_ns INTEGER NOT NULL,
 PRIMARY KEY(source_kind, source_id)
) WITHOUT ROWID;
CREATE UNIQUE INDEX idx_conversation_plan_links_leaf ON conversation_plan_links(plan_id, task_id) WHERE state = 'active';
CREATE INDEX idx_conversation_plan_links_plan ON conversation_plan_links(plan_id);
