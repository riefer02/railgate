CREATE TABLE ledger_anchors (
    tenant_id TEXT NOT NULL,
    principal TEXT NOT NULL,
    run_id TEXT NOT NULL,
    day DATE NOT NULL,
    head_seq BIGINT NOT NULL CHECK (head_seq > 0),
    head_hash BYTEA NOT NULL CHECK (octet_length(head_hash) = 32),
    row_count BIGINT NOT NULL CHECK (row_count = head_seq),
    created_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, principal, run_id, day)
);

CREATE FUNCTION reject_ledger_anchor_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'ledger anchors are append-only' USING ERRCODE = '55000';
END;
$$;

CREATE TRIGGER ledger_anchors_no_change
    BEFORE UPDATE OR DELETE ON ledger_anchors
    FOR EACH ROW EXECUTE FUNCTION reject_ledger_anchor_change();
COMMENT ON TRIGGER ledger_anchors_no_change ON ledger_anchors IS
    'Preserve published checkpoint coordinates for retry and reconciliation, even if a database role has write grants.';
CREATE TRIGGER ledger_anchors_no_truncate
    BEFORE TRUNCATE ON ledger_anchors
    FOR EACH STATEMENT EXECUTE FUNCTION reject_ledger_anchor_change();

-- The bundled deployment migrates as its application role. Deployments with
-- separate roles grant their anchor writer SELECT and INSERT only.
REVOKE UPDATE, DELETE, TRUNCATE ON ledger_anchors FROM CURRENT_USER, PUBLIC;

CREATE INDEX call_ledger_occurred_at_idx ON call_ledger (occurred_at);
