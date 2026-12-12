-- A refusal or escalation must say why. These are bounded, printable
-- identifiers of the cause and the handoff, not payloads.
ALTER TABLE artifacts ADD COLUMN reason TEXT
    CHECK (reason IS NULL OR length(reason) BETWEEN 1 AND 512);
ALTER TABLE artifacts ADD COLUMN handoff TEXT
    CHECK (handoff IS NULL OR length(handoff) BETWEEN 1 AND 512);

DROP VIEW IF EXISTS artifact_costs;
CREATE VIEW artifact_costs AS
SELECT a.id, a.tenant_id, a.principal, a.batch_id, a.kind, a.status, a.produced_at,
       a.external_ref, a.runtime_job_id,
       count(t.seq) AS attempts, coalesce(sum(t.cost_micros), 0) AS cost_micros,
       a.billing_unit, a.reason, a.handoff
FROM artifacts a LEFT JOIN artifact_attempts t ON t.artifact_id = a.id
GROUP BY a.tenant_id, a.principal, a.batch_id, a.id;
