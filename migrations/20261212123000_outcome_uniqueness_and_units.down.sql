DROP VIEW artifact_unit_totals;
DROP INDEX artifacts_outcome_runtime_job_idx;
CREATE INDEX artifacts_produced_runtime_job_idx
    ON artifacts (tenant_id, runtime_job_id)
    WHERE status = 'produced' AND runtime_job_id IS NOT NULL;
