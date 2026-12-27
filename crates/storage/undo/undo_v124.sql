-- test-only reconstruction of the v123 schema (no cloud environment ledger), not a production compatibility path.
DROP TRIGGER cloud_environments_kept;
DROP TRIGGER cloud_environments_destroy_request_kept;
DROP TRIGGER cloud_environments_binding_immutable;
DROP TRIGGER cloud_environments_no_replace;
DROP TABLE cloud_environments;
