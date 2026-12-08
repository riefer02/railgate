-- Make the tenant/principal/batch filter a grouping key so the planner can
-- push it below the aggregate instead of grouping every artifact first.
CREATE OR REPLACE VIEW artifact_costs AS
SELECT a.id, a.tenant_id, a.principal, a.batch_id, a.kind, a.status, a.produced_at,
       a.external_ref, a.runtime_job_id,
       count(t.seq) AS attempts, coalesce(sum(t.cost_micros), 0) AS cost_micros
FROM artifacts a LEFT JOIN artifact_attempts t ON t.artifact_id = a.id
GROUP BY a.tenant_id, a.principal, a.batch_id, a.id;
