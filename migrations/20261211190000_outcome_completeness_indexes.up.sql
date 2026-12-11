-- The outcome-completeness report joins durable admission to the best-effort
-- audit row. The ledger side filters by tenant and time; the audit side is
-- probed by request id, which had no index.
CREATE INDEX call_ledger_tenant_time_idx
    ON call_ledger (tenant_id, occurred_at);

CREATE INDEX data_audit_events_request_idx
    ON data_audit_events (tenant_id, request_id)
    WHERE request_id IS NOT NULL;
