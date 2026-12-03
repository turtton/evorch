-- Test fixture only: reproduce the v99 shape.
DROP TABLE learning_progress_messages;
DROP TABLE learning_progress_runs;
DROP TABLE learning_progress;
ALTER TABLE learning_claims DROP COLUMN is_boundary;
