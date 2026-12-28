-- test-only reconstruction of the v126 schema (no cloud dispatch journal), not a production compatibility path.
DROP TRIGGER cloud_dispatches_admit;
DROP TRIGGER cloud_dispatches_kept;
DROP TRIGGER cloud_dispatches_immutable;
DROP TABLE cloud_dispatches;
