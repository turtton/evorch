-- The counts of the wake sources of an `ask_user` group; the sources themselves are
-- `user_question_refs` rows. It follows its first question through ON DELETE CASCADE.
CREATE TABLE user_question_wake (
 first_question_id TEXT PRIMARY KEY REFERENCES user_questions(id) ON DELETE CASCADE,
 omitted INTEGER NOT NULL CHECK(omitted >= 0), total INTEGER NOT NULL CHECK(total >= omitted),
 overflow INTEGER NOT NULL CHECK(overflow IN (0,1)), incomplete INTEGER NOT NULL CHECK(incomplete IN (0,1))
) WITHOUT ROWID;
