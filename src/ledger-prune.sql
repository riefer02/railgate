-- The operator path locks and verifies these runs and syncs their signed tombstones
-- before calling this statement. Both deletions and the audit intent commit together.
WITH candidates AS (
    SELECT tenant_id, principal, run_id FROM jsonb_to_recordset($1::jsonb)
        AS item(tenant_id text, principal text, run_id text)
),
removed_ledger AS (
    DELETE FROM call_ledger l USING candidates c
    WHERE (l.tenant_id, l.principal, l.run_id) = (c.tenant_id, c.principal, c.run_id)
    RETURNING 1
),
removed_runs AS (
    DELETE FROM run_state r USING candidates c
    WHERE (r.tenant_id, r.principal, r.run_id) = (c.tenant_id, c.principal, c.run_id)
    RETURNING 1
),
audit AS (
    INSERT INTO audit_outbox (actor, source_ip, action, subject, request_id, detail)
    SELECT $2, $3, 'ledger.prune', run_id, $4,
           jsonb_build_object('tenant_id', tenant_id, 'principal', principal)
    FROM candidates
)
SELECT (SELECT count(*) FROM removed_ledger), (SELECT count(*) FROM removed_runs)
