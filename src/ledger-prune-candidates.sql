WITH candidates AS MATERIALIZED (
    SELECT r.tenant_id, r.principal, r.run_id, r.updated_at, r.last_hash,
           now() AS evaluated_at, coalesce(p.days::bigint * 86400, $1) AS retention_seconds,
           p.days IS NOT NULL AS tenant_override,
           EXISTS (
               SELECT 1 FROM invoice_input_exports e
               WHERE (e.tenant_id, e.principal, e.run_id, e.last_hash) =
                     (r.tenant_id, r.principal, r.run_id, r.last_hash)
           ) AS exported
    FROM run_state r
    LEFT JOIN tenant_ledger_retention p ON p.tenant_id = r.tenant_id
    WHERE r.last_seq > 0 AND ($7::text IS NULL OR r.tenant_id = $7)
      AND coalesce(p.days::bigint * 86400, $1) > 0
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
)
SELECT tenant_id, principal, run_id, updated_at, evaluated_at, retention_seconds, tenant_override, exported
FROM candidates ORDER BY updated_at, tenant_id, principal, run_id
