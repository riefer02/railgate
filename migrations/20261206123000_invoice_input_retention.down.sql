DO $$
BEGIN
    LOCK TABLE call_ledger, invoice_input_exports IN SHARE MODE;
    IF EXISTS (
        SELECT 1 FROM archived_invoice_calls a
        WHERE NOT EXISTS (
            SELECT 1 FROM call_ledger l
            WHERE (l.id, l.tenant_id, l.principal, l.run_id) =
                  (a.id, a.tenant_id, a.principal, a.run_id)
        )
    ) THEN
        RAISE EXCEPTION 'invoice input rollback would remove the only retained ledger inputs';
    END IF;
    DROP VIEW archived_invoice_calls;
    DROP TABLE ledger_retention_refusals;
    DROP TABLE invoice_input_exports;
    DROP TABLE tenant_ledger_retention;
END;
$$;
