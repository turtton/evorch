-- test-only reconstruction of the v130 schema (no GitHub binding state), not a production compatibility path.
DROP INDEX github_binding_state_thread;
DROP TABLE github_binding_state;
DROP TABLE github_intake_state;
