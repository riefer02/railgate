DROP VIEW IF EXISTS artifact_costs;
CREATE VIEW artifact_costs AS
SELECT a.id, a.tenant_id, a.principal, a.batch_id, a.kind, a.status, a.produced_at,
       a.external_ref, a.runtime_job_id,
       count(t.seq) AS attempts, coalesce(sum(t.cost_micros), 0) AS cost_micros,
       a.billing_unit
FROM artifacts a LEFT JOIN artifact_attempts t ON t.artifact_id = a.id
GROUP BY a.tenant_id, a.principal, a.batch_id, a.id;

ALTER TABLE artifacts DROP COLUMN handoff;
ALTER TABLE artifacts DROP COLUMN reason;
