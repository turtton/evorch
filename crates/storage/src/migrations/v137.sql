-- apply_migrations supplies the transaction and user_version guard.
-- Records of withdrawn lane instructions that a person has to be able to see: those an update
-- collected, and those whose lead could not be told. `not_yet` exists only for the former.
CREATE TABLE lane_instruction_withdrawals (
 withdrawal_id INTEGER PRIMARY KEY,
 lane_id TEXT NOT NULL REFERENCES lanes(lane_id) ON DELETE CASCADE,
 withdrawn_instructions INTEGER NOT NULL CHECK(typeof(withdrawn_instructions)='integer' AND withdrawn_instructions>0),
 cause TEXT NOT NULL CHECK(cause IN ('management_change','update_closed_lane','update_earlier_management')),
 change_revision INTEGER NOT NULL CHECK(typeof(change_revision)='integer'),
 notice TEXT NOT NULL CHECK(notice IN ('not_yet','sent','unreachable')),
 reason TEXT CHECK((notice='unreachable')=(reason IS NOT NULL) AND (reason IS NULL OR length(CAST(reason AS BLOB)) BETWEEN 1 AND 256)),
 recorded_at_ns INTEGER NOT NULL CHECK(typeof(recorded_at_ns)='integer')
);
CREATE INDEX lane_instruction_withdrawals_lane ON lane_instruction_withdrawals(lane_id,withdrawal_id);
CREATE INDEX lane_instruction_withdrawals_not_yet ON lane_instruction_withdrawals(withdrawal_id) WHERE notice='not_yet';
CREATE TRIGGER fence_lane_instruction_withdrawals_insert BEFORE INSERT ON lane_instruction_withdrawals
WHEN EXISTS(SELECT 1 FROM lanes WHERE lane_id=NEW.lane_id AND thread_id IN (SELECT thread_id FROM thread_tombstones))
BEGIN SELECT RAISE(ABORT,'run or thread is tombstoned'); END;

