-- Ledger and spend rows carry a tenant id without a foreign key: an OAuth
-- tenant need not have a provisioned `tenants` row, so a plain reference would
-- reject legitimate traffic. That leaves a delete-then-recreate hole, where a
-- new tenant inherits an old run's counters, chain head, anchors, and daily
-- spend.
--
-- Refuse the delete while any of that state exists. The SQLSTATE matches a
-- foreign-key violation so the admin service reports the same conflict a
-- referencing table would.
CREATE FUNCTION reject_tenant_delete_with_ledger() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM run_state WHERE tenant_id = OLD.id)
       OR EXISTS (SELECT 1 FROM call_ledger WHERE tenant_id = OLD.id)
       OR EXISTS (SELECT 1 FROM ledger_anchors WHERE tenant_id = OLD.id)
       OR EXISTS (SELECT 1 FROM principal_daily_spend WHERE tenant_id = OLD.id)
    THEN
        RAISE EXCEPTION 'tenant % still owns ledger or spend state', OLD.id
            USING ERRCODE = '23503';
    END IF;
    RETURN OLD;
END;
$$;

CREATE TRIGGER tenants_reject_delete_with_ledger
    BEFORE DELETE ON tenants
    FOR EACH ROW EXECUTE FUNCTION reject_tenant_delete_with_ledger();
