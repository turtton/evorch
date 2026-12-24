-- test-only reconstruction of the v121 schema (no lane attention read indexes), not a production compatibility path.
DROP INDEX idx_lanes_lead_id;
DROP INDEX lane_notifications_lane_pending;
DROP INDEX lane_question_routes_lane;
