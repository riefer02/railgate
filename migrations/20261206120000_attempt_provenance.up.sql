-- Derive the ledger columns from audit detail, which the existing chain
-- already hashes. The down migration can drop the projections without
-- losing evidence or invalidating either version of the hash.
ALTER TABLE call_ledger
    ADD COLUMN model_id TEXT
        GENERATED ALWAYS AS (detail #>> '{provenance,model_id}') STORED
        CHECK (model_id ~ '^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}$'),
    ADD COLUMN prompt_revision TEXT
        GENERATED ALWAYS AS (detail #>> '{provenance,prompt_revision}') STORED
        CHECK (prompt_revision ~ '^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}$'),
    ADD COLUMN policy_version TEXT
        GENERATED ALWAYS AS (detail #>> '{provenance,policy_version}') STORED
        CHECK (policy_version ~ '^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}$');

ALTER TABLE artifact_attempts
    ADD COLUMN model_id TEXT CHECK (model_id ~ '^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}$'),
    ADD COLUMN prompt_revision TEXT CHECK (prompt_revision ~ '^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}$'),
    ADD COLUMN policy_version TEXT CHECK (policy_version ~ '^[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,127}$');
