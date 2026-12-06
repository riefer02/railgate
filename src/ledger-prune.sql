WITH candidates AS MATERIALIZED (
    SELECT r.tenant_id, r.principal, r.run_id, r.updated_at, r.last_hash,
           r.last_seq = 0 OR EXISTS (
               SELECT 1 FROM invoice_input_exports e
               WHERE (e.tenant_id, e.principal, e.run_id, e.last_hash) =
                     (r.tenant_id, r.principal, r.run_id, r.last_hash)
           ) AS exported
    FROM run_state r
    LEFT JOIN tenant_ledger_retention p ON p.tenant_id = r.tenant_id
    WHERE coalesce(p.days::bigint * 86400, $1) > 0
      AND r.updated_at < now() - (coalesce(p.days::bigint * 86400, $1) * interval '1 second')
      AND ($3::timestamptz IS NULL OR
           (r.updated_at, r.tenant_id, r.principal, r.run_id) > ($3, $4, $5, $6))
    ORDER BY r.updated_at, r.tenant_id, r.principal, r.run_id
    LIMIT $2 FOR UPDATE OF r
),
refusals AS (
    INSERT INTO ledger_retention_refusals (tenant_id, principal, run_id, last_hash)
    SELECT tenant_id, principal, run_id, last_hash FROM candidates WHERE NOT exported
    ON CONFLICT DO NOTHING
),
removed_ledger AS (
    DELETE FROM call_ledger l USING candidates c
    WHERE c.exported AND (l.tenant_id, l.principal, l.run_id) = (c.tenant_id, c.principal, c.run_id)
),
removed_runs AS (
    DELETE FROM run_state r USING candidates c
    WHERE c.exported AND (r.tenant_id, r.principal, r.run_id) = (c.tenant_id, c.principal, c.run_id)
    RETURNING 1
)
SELECT c.*, (SELECT count(*) FROM candidates) AS scanned,
       (SELECT count(*) FROM removed_runs) AS removed,
       (SELECT count(*) FROM candidates WHERE NOT exported) AS refused
FROM candidates c ORDER BY updated_at DESC, tenant_id DESC, principal DESC, run_id DESC LIMIT 1
