CREATE INDEX artifact_attempts_run_idx ON artifact_attempts (tenant_id, principal, run_id);

CREATE VIEW artifact_attempt_sources AS
SELECT id AS ledger_id, tenant_id, principal, run_id, seq, occurred_at, decision, cost_micros,
       model_id, prompt_revision, policy_version, 1 AS preference
FROM call_ledger
UNION ALL
SELECT id, tenant_id, principal, run_id, seq, occurred_at, decision, cost_micros,
       model_id, prompt_revision, policy_version, 2 AS preference
FROM archived_invoice_calls
UNION ALL
SELECT ledger_id, tenant_id, principal, run_id, seq, occurred_at, decision, cost_micros,
       model_id, prompt_revision, policy_version, 0 AS preference
FROM artifact_attempts;
