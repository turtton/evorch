-- The context a request's provider reported as occupied when the request ended: the size of the
-- conversation, not the tokens the request billed. NULL when the provider reported none. Rows
-- written earlier stay NULL; the daily rollup does not carry it.
ALTER TABLE usage_requests ADD COLUMN context_tokens INTEGER;
