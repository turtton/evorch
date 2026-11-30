DROP TRIGGER cold_publication_intent_revision;
DROP TRIGGER cold_publication_intent_insert;
DROP TRIGGER cold_publication_intent_delete;
DROP TRIGGER cold_publication_tombstone;
DROP TRIGGER cold_publication_release;
DROP TRIGGER cold_publication_header_insert;
DROP TRIGGER cold_publication_header_update;
DROP TRIGGER cold_publication_header_delete;
DROP TRIGGER cold_publication_follow_up_update;
DROP TRIGGER cold_publication_follow_up_delete;
DROP TRIGGER cold_publication_invalidate_insert;
DROP VIEW cold_publication_members;
DROP VIEW cold_publication_invalidate;
DROP TRIGGER invalidate_restart_manifest_delete;
DROP TRIGGER invalidate_restart_manifest_supersede;
CREATE TRIGGER invalidate_restart_manifest_delete BEFORE DELETE ON recovery_manifests
BEGIN
 UPDATE restart_transactions SET phase='invalidated', revision=revision+1,
 failure_reason='manifest deleted'
 WHERE restart_id IN (SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id)
 AND phase NOT IN ('completed','aborted','invalidated','superseded');
END;
CREATE TRIGGER invalidate_restart_manifest_supersede AFTER UPDATE OF superseded ON recovery_manifests
WHEN NEW.superseded=1 AND OLD.superseded=0
BEGIN
 UPDATE restart_transactions SET phase='superseded', revision=revision+1,
 failure_reason='manifest superseded'
 WHERE restart_id IN (SELECT restart_id FROM restart_components WHERE manifest_id=OLD.manifest_id AND disposition='retry_pending')
 AND phase NOT IN ('completed','aborted','invalidated','superseded');
END;
