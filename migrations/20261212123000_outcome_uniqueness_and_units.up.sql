-- One runtime job has one outcome. The previous index covered only produced
-- artifacts, so a refused or escalated row could coexist with a produced one.
-- Fail loudly if existing data already violates the rule; an operator must
-- choose which outcome is authoritative.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM artifacts
        WHERE runtime_job_id IS NOT NULL
          AND status IN ('produced', 'refused', 'escalated')
        GROUP BY tenant_id, runtime_job_id
        HAVING count(*) > 1
    ) THEN
        RAISE EXCEPTION
            'duplicate runtime outcomes exist; resolve them before applying this migration';
    END IF;
END
$$;

DROP INDEX IF EXISTS artifacts_produced_runtime_job_idx;
CREATE UNIQUE INDEX artifacts_outcome_runtime_job_idx
    ON artifacts (tenant_id, runtime_job_id)
    WHERE runtime_job_id IS NOT NULL
      AND status IN ('produced', 'refused', 'escalated');

-- Cost is per outcome, but a caller may choose more than one billing unit in a
-- batch. Expose the unit split without changing the artifact totals.
CREATE VIEW artifact_unit_totals AS
SELECT a.tenant_id, a.principal, a.batch_id, a.billing_unit,
       count(DISTINCT a.id) FILTER (WHERE a.status = 'produced') AS produced,
       count(DISTINCT a.id) FILTER (WHERE a.status = 'refused') AS refused,
       count(DISTINCT a.id) FILTER (WHERE a.status = 'escalated') AS escalated,
       count(DISTINCT a.id) FILTER (WHERE a.status = 'failed') AS failed,
       coalesce(sum(t.cost_micros), 0) AS cost_micros
FROM artifacts a
LEFT JOIN artifact_attempts t ON t.artifact_id = a.id
GROUP BY a.tenant_id, a.principal, a.batch_id, a.billing_unit;
