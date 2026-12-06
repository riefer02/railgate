-- A duration controls pruning, not which historical days are complete.
CREATE TABLE call_invoice_coverage (
    tenant_id TEXT REFERENCES tenants(id) ON DELETE CASCADE,
    first_day DATE NOT NULL CHECK (isfinite(first_day)),
    UNIQUE NULLS NOT DISTINCT (tenant_id)
);

-- Before the guard, ledger retention left no durable record of deleted inputs.
INSERT INTO call_invoice_coverage (first_day)
VALUES ((clock_timestamp() AT TIME ZONE 'UTC')::date + 1);
