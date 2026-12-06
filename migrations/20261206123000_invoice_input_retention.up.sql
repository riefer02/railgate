CREATE TABLE tenant_ledger_retention (
    tenant_id TEXT PRIMARY KEY REFERENCES tenants(id) ON DELETE CASCADE,
    days INTEGER NOT NULL CHECK (days BETWEEN 30 AND 36500)
);

CREATE TABLE invoice_input_exports (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    tenant_id TEXT NOT NULL,
    principal TEXT NOT NULL,
    run_id TEXT NOT NULL,
    last_hash BYTEA NOT NULL CHECK (octet_length(last_hash) = 32),
    exported_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    payload TEXT NOT NULL,
    payload_sha256 BYTEA NOT NULL CHECK (payload_sha256 = sha256(convert_to(payload, 'UTF8'))),
    UNIQUE (tenant_id, principal, run_id, last_hash)
);

CREATE TABLE ledger_retention_refusals (
    tenant_id TEXT NOT NULL,
    principal TEXT NOT NULL,
    run_id TEXT NOT NULL,
    last_hash BYTEA NOT NULL CHECK (octet_length(last_hash) = 32),
    first_refused_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, principal, run_id, last_hash)
);

CREATE VIEW archived_invoice_calls AS
SELECT export.tenant_id, export.principal, export.run_id, c.*
FROM invoice_input_exports export
CROSS JOIN LATERAL jsonb_to_recordset(export.payload::jsonb->'calls') AS c(
    id bigint, seq bigint, occurred_at timestamptz, decision text, units bigint, unit_kind text,
    cost_micros bigint, model_id text, prompt_revision text, policy_version text
);
