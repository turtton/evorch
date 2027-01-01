-- apply_migrations supplies the transaction and user_version guard.
-- The persistent state of the GitHub intake bindings (`[github.bindings.<name>]`). No build
-- writes a row yet: the GitHub intake is not enabled.
-- `github_intake_state` is the only source of new generations and revisions, so a value is
-- never issued twice. `github_binding_state` keeps the identity of each binding the host has
-- observed; `intake_thread` also names the thread the binding reserves. The rows are not
-- content of a thread: deleting a thread keeps them and no tombstone fences them.
CREATE TABLE github_intake_state (
 id INTEGER PRIMARY KEY CHECK(id = 1),
 last_generation INTEGER NOT NULL CHECK(typeof(last_generation) = 'integer' AND last_generation >= 0),
 last_revision INTEGER NOT NULL CHECK(typeof(last_revision) = 'integer' AND last_revision >= 0)
);
INSERT INTO github_intake_state(id, last_generation, last_revision) VALUES (1, 0, 0);
CREATE TABLE github_binding_state (
 binding_key TEXT PRIMARY KEY NOT NULL CHECK(typeof(binding_key) = 'text' AND length(binding_key) > 0),
 project_root TEXT NOT NULL CHECK(typeof(project_root) = 'text'),
 intake_thread TEXT CHECK(intake_thread IS NULL OR typeof(intake_thread) = 'text'),
 generation INTEGER NOT NULL CHECK(typeof(generation) = 'integer' AND generation > 0),
 config_revision INTEGER NOT NULL CHECK(typeof(config_revision) = 'integer' AND config_revision > 0),
 config_fp TEXT NOT NULL CHECK(typeof(config_fp) = 'text'),
 removed INTEGER NOT NULL CHECK(removed IN (0, 1))
);
CREATE INDEX github_binding_state_thread ON github_binding_state(intake_thread);
