-- What an `ask_user` group refers to, and which earlier group it replaced. Both follow their
-- question rows through ON DELETE CASCADE. No kind or origin CHECK: a later origin needs no
-- migration.
CREATE TABLE user_question_refs (
 first_question_id TEXT NOT NULL REFERENCES user_questions(id) ON DELETE CASCADE,
 position INTEGER NOT NULL CHECK(position >= 0),
 kind TEXT NOT NULL, target TEXT NOT NULL CHECK(json_valid(target)), origin TEXT NOT NULL,
 PRIMARY KEY(first_question_id, position)) WITHOUT ROWID;
CREATE TABLE user_question_supersessions (
 old_first_question_id TEXT PRIMARY KEY REFERENCES user_questions(id) ON DELETE CASCADE,
 new_first_question_id TEXT NOT NULL UNIQUE REFERENCES user_questions(id) ON DELETE CASCADE,
 thread_id TEXT NOT NULL, replaced_created_at_ns INTEGER NOT NULL, superseded_at_ns INTEGER NOT NULL);
CREATE INDEX user_question_supersessions_thread ON user_question_supersessions(thread_id);
