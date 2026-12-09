-- #1572: the notice an `activated_claim_requires_chat_resume` failure report gives (a human
-- must continue the lane chat) is used up once a human's explicit continuation of that chat
-- committed. The report, its outbox entry and the receipts stay as written; readers of "the
-- current report" skip a notice whose episode carries this mark, instead of a new report
-- pretending the lane works again. It is neither a claim release nor a permission to recover,
-- and it is not the episode's `resolved` state, which delivery-side reasons also set.
ALTER TABLE lane_recovery_episodes ADD COLUMN notice_consumed INTEGER NOT NULL DEFAULT 0 CHECK (notice_consumed IN (0, 1));
