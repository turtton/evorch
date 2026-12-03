-- Test-only reconstruction of v94; never a production downgrade.
ALTER TABLE usage_requests DROP COLUMN context_tokens;
