-- test-only reconstruction of the v120 schema (no usage_requests generation columns), not a production compatibility path.
ALTER TABLE usage_requests DROP COLUMN generation_span_usable;
ALTER TABLE usage_requests DROP COLUMN generation_ttft_ms;
