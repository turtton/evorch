-- apply_migrations supplies the transaction and user_version guard.
-- The policy a lane had before a person detached it ('attached' or 'summary'), so that a later
-- reattach restores it. NULL for a managed lane and for a lane detached before this column
-- existed, which a reattach treats as 'summary'. Set only in the transaction that detaches.
ALTER TABLE lanes ADD COLUMN detached_from_policy TEXT
  CHECK (detached_from_policy IN ('attached','summary'));
