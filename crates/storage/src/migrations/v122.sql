-- apply_migrations supplies the transaction and user_version guard.
-- Index-only: the lane attention read path (ListLeadAttention, GetLane) looks up one lane's
-- pending question routes and pending notices, and one lead's lanes in lane id order, by
-- point searches instead of scanning every lane. No data changes.
CREATE INDEX lane_question_routes_lane ON lane_question_routes(lane_id, management_revision, question_id);
CREATE INDEX lane_notifications_lane_pending ON lane_notifications(lane_id, management_revision, destination_thread_id) WHERE state='pending';
CREATE INDEX idx_lanes_lead_id ON lanes(lead_thread_id, lane_id) WHERE lead_thread_id IS NOT NULL;
