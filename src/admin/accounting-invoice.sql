WITH policy AS (
    SELECT coalesce((SELECT days::bigint * 86400 FROM tenant_ledger_retention WHERE tenant_id = $1),
                    $6::bigint) AS retention_secs,
           (SELECT first_day FROM call_invoice_coverage WHERE tenant_id = $1 OR tenant_id IS NULL
            ORDER BY tenant_id NULLS LAST LIMIT 1) AS first_complete_day
),
dates AS (
    SELECT $3::text::date AS starts, $4::text::date AS ends, $5::text::date AS invoiced
),
invoice_window AS (
    SELECT starts::timestamp AT TIME ZONE 'UTC' AS start_at,
           (ends + 1)::timestamp AT TIME ZONE 'UTC' AS end_at, invoiced
    FROM dates CROSS JOIN policy
    WHERE isfinite(starts) AND isfinite(ends) AND isfinite(invoiced)
      AND starts <= ends AND ends <= invoiced AND invoiced < (now() AT TIME ZONE 'UTC')::date
      AND ($2 <> 'call' OR (starts >= first_complete_day AND (retention_secs = 0
           OR starts::timestamp AT TIME ZONE 'UTC' >= now() - (retention_secs * interval '1 second'))))
),
agreement AS (
    SELECT p.currency, p.price_micros, p.effective_day
    FROM unit_prices p CROSS JOIN invoice_window w
    WHERE p.tenant_id = $1 AND p.unit_kind = $2 AND p.effective_day <= w.invoiced
      AND p.recorded_at < ((w.invoiced + 1)::timestamp AT TIME ZONE 'UTC')
    ORDER BY p.effective_day DESC LIMIT 1
),
billable_calls AS (
    SELECT id, units FROM call_ledger CROSS JOIN invoice_window
    WHERE $2 = 'call' AND unit_kind = 'call' AND decision = 'allow' AND tenant_id = $1
      AND occurred_at >= start_at AND occurred_at < end_at
    UNION
    SELECT id, units FROM archived_invoice_calls CROSS JOIN invoice_window
    WHERE $2 = 'call' AND unit_kind = 'call' AND decision = 'allow' AND tenant_id = $1
      AND occurred_at >= start_at AND occurred_at < end_at
),
billable AS (
    SELECT units FROM billable_calls
    UNION ALL
    SELECT 1 FROM artifacts CROSS JOIN invoice_window
    WHERE $2 = 'artifact' AND status = 'produced' AND tenant_id = $1
      AND produced_at >= start_at AND produced_at < end_at
),
totals AS (SELECT coalesce(sum(units), 0) AS units FROM billable)
SELECT jsonb_build_object(
    'tenant_id', $1::text, 'unit_kind', $2::text, 'invoice_day', w.invoiced,
    'from', $3::text, 'through', $4::text, 'effective_day', a.effective_day,
    'currency', a.currency, 'units', t.units::text, 'price_micros', a.price_micros::text,
    'total_micros', (t.units * a.price_micros)::text
)
FROM agreement a CROSS JOIN totals t CROSS JOIN invoice_window w;
