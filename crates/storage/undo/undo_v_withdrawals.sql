-- test-only reconstruction of the schema without instruction withdrawal records, not a
-- production compatibility path. The instructions the migration collected stay withdrawn.
DROP TABLE lane_instruction_withdrawals;
