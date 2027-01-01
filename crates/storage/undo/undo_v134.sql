-- test-only reconstruction of the v133 schema (no GitHub candidate ledger), not a production
-- compatibility path.
DROP TRIGGER github_candidate_receipts_kept;
DROP TABLE github_candidate_budget;
DROP TABLE github_candidate_receipts;
DROP TABLE github_candidates;
DROP TABLE github_candidate_routes;
