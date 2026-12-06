ALTER TABLE artifact_attempts DROP COLUMN model_id, DROP COLUMN prompt_revision, DROP COLUMN policy_version;
ALTER TABLE call_ledger DROP COLUMN model_id, DROP COLUMN prompt_revision, DROP COLUMN policy_version;
