-- apply_migrations supplies the transaction and user_version guard.
-- Per-thread reads of the cloud ledger for restore (ADR 0056 §10, U3b-4b). Indexes only:
-- building them reads the existing rows but changes neither their format nor their content.
CREATE INDEX cloud_destroy_ops_env ON cloud_destroy_ops(provider, env_name);
CREATE INDEX cloud_destroy_ops_thread ON cloud_destroy_ops(thread_id);
-- Destroys that name neither a readable environment nor a thread (empty in a healthy ledger).
CREATE INDEX cloud_destroy_ops_unattributed ON cloud_destroy_ops(op_id)
 WHERE (typeof(env_name) <> 'text'
    OR length(CAST(env_name AS BLOB)) NOT BETWEEN 1 AND 63
    OR length(CAST(env_name AS BLOB)) <> length(env_name)
    OR env_name NOT GLOB '[a-z]*' OR env_name GLOB '*[^a-z0-9-]*')
   AND typeof(thread_id) <> 'text';
