-- This view is a write-only sink for evidence changes. It keeps the verdict
-- and quarantine atomic with the statement that first observed the change.
CREATE VIEW cold_publication_invalidate AS
 SELECT restart_id FROM restart_transactions WHERE 0;
CREATE TRIGGER cold_publication_invalidate_insert
 INSTEAD OF INSERT ON cold_publication_invalidate
BEGIN
 UPDATE restart_transactions
 SET phase='invalidated', revision=revision+1,
     failure_reason='adopted clean stop pending state changed; transaction needs attention'
 WHERE restart_id=NEW.restart_id AND purpose='clean_stop' AND phase='adopted';
 UPDATE restart_components
 SET disposition='quarantined', revision=revision+1,
     reason=(SELECT failure_reason FROM restart_transactions WHERE restart_id=NEW.restart_id)
 WHERE restart_id=NEW.restart_id AND disposition='retry_pending' AND changes()=1;
END;

-- A normally activated or passively retained graph consumes predecessor
-- evidence first, in the same writer transaction. A release alone does not.
CREATE VIEW cold_publication_members AS
 SELECT e.restart_id, e.run_id, e.manifest_id, e.member_json
 FROM restart_expected_members e
 JOIN restart_transactions t USING(restart_id)
 JOIN restart_components c USING(restart_id,manifest_id)
 WHERE t.purpose='clean_stop' AND t.phase='adopted'
 AND c.disposition NOT IN ('activated','archived_waiting');

-- Payload/incarnation writes also pass through here: v61 advances the revision.
-- Preparation inserts the matching reservation before advancing the revision.
CREATE TRIGGER cold_publication_intent_revision AFTER UPDATE OF revision ON resume_intents
WHEN NEW.revision IS NOT OLD.revision
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT m.restart_id FROM cold_publication_members m WHERE m.run_id=OLD.run_id
 AND NOT EXISTS(
  SELECT 1 FROM recovery_claims c JOIN recovery_claim_members r USING(claim_id)
  WHERE c.manifest_id=m.manifest_id AND c.state='prepared' AND r.run_id=NEW.run_id
  AND r.old_incarnation=NEW.incarnation AND r.reserved_revision=NEW.revision
  AND NEW.revision=OLD.revision+1
 );
END;
CREATE TRIGGER cold_publication_intent_insert AFTER INSERT ON resume_intents
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM cold_publication_members WHERE run_id=NEW.run_id;
END;
CREATE TRIGGER cold_publication_intent_delete BEFORE DELETE ON resume_intents
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM cold_publication_members WHERE run_id=OLD.run_id;
END;
CREATE TRIGGER cold_publication_tombstone AFTER INSERT ON run_tombstones
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM cold_publication_members WHERE run_id=NEW.run_id;
END;

-- Allow a healthy release. An already-stale claim must not hide the changed
-- evidence just because the writer is about to change its disposition.
CREATE TRIGGER cold_publication_release BEFORE UPDATE OF state ON recovery_claims
WHEN OLD.state='prepared' AND NEW.state='released'
AND EXISTS(
 SELECT 1 FROM recovery_claim_members r LEFT JOIN resume_intents i USING(run_id)
 WHERE r.claim_id=OLD.claim_id
 AND (i.revision IS NOT r.reserved_revision OR i.incarnation IS NOT r.old_incarnation)
)
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id;
END;

-- Extend rather than race the legacy manifest triggers. Keep their behavior
-- for non-cold/non-adopted transactions and for already consumed evidence.
DROP TRIGGER invalidate_restart_manifest_delete;
DROP TRIGGER invalidate_restart_manifest_supersede;
CREATE TRIGGER invalidate_restart_manifest_delete BEFORE DELETE ON recovery_manifests
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id
 AND disposition NOT IN ('activated','archived_waiting');
 UPDATE restart_transactions SET phase='invalidated', revision=revision+1,
 failure_reason='manifest deleted'
 WHERE restart_id IN (SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id)
 AND phase NOT IN ('completed','aborted','invalidated','superseded');
END;
CREATE TRIGGER invalidate_restart_manifest_supersede AFTER UPDATE OF superseded ON recovery_manifests
WHEN NEW.superseded=1 AND OLD.superseded=0
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id
 AND disposition NOT IN ('activated','archived_waiting');
 UPDATE restart_transactions SET phase='superseded', revision=revision+1,
 failure_reason='manifest superseded'
 WHERE restart_id IN (SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id AND disposition='retry_pending')
 AND phase NOT IN ('completed','aborted','invalidated','superseded');
END;

CREATE TRIGGER cold_publication_header_insert AFTER INSERT ON run_contexts
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM cold_publication_members WHERE run_id=NEW.run_id;
END;
CREATE TRIGGER cold_publication_header_update AFTER UPDATE OF header_rev ON run_contexts
WHEN NEW.header_rev IS NOT OLD.header_rev
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM cold_publication_members WHERE run_id=OLD.run_id;
END;
CREATE TRIGGER cold_publication_header_delete BEFORE DELETE ON run_contexts
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT restart_id FROM cold_publication_members WHERE run_id=OLD.run_id;
END;

-- Only accepted user input already in this cut contributes authority. New or
-- unrelated receipts do not change that evidence.
CREATE TRIGGER cold_publication_follow_up_update AFTER UPDATE OF status ON host_input_receipts
WHEN OLD.status='accepted' AND NEW.status!='accepted'
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT m.restart_id FROM cold_publication_members m
 WHERE m.run_id=OLD.run_id AND EXISTS(
  SELECT 1 FROM json_each(CASE WHEN json_valid(m.member_json) THEN m.member_json END,'$.pending_follow_up_ids')
  WHERE value=OLD.prompt_id
 );
END;
CREATE TRIGGER cold_publication_follow_up_delete BEFORE DELETE ON host_input_receipts
WHEN OLD.status='accepted'
BEGIN
 INSERT INTO cold_publication_invalidate
 SELECT m.restart_id FROM cold_publication_members m
 WHERE m.run_id=OLD.run_id AND EXISTS(
  SELECT 1 FROM json_each(CASE WHEN json_valid(m.member_json) THEN m.member_json END,'$.pending_follow_up_ids')
  WHERE value=OLD.prompt_id
 );
END;
