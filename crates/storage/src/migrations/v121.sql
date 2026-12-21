-- apply_migrations supplies the transaction and user_version guard.
-- The first observed generation output of a streaming attempt and whether its span is usable
-- for a generation-rate estimate. Both are NULL / 0 for rows written before the observation
-- existed and for attempts that observed none; nothing is inferred or backfilled for them.
ALTER TABLE usage_requests ADD COLUMN generation_ttft_ms INTEGER;
ALTER TABLE usage_requests ADD COLUMN generation_span_usable INTEGER NOT NULL DEFAULT 0;
