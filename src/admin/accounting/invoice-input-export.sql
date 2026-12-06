WITH calls AS MATERIALIZED (
    SELECT id, seq, occurred_at, decision, units, unit_kind, cost_micros,
           encode(chain_hash, 'hex') AS hash, model_id, prompt_revision, policy_version
    FROM call_ledger WHERE tenant_id = $1 AND principal = $2 AND run_id = $3
),
outputs AS (
    SELECT id, kind, status, produced_at, runtime_job_id, batch_id
    FROM artifacts a WHERE tenant_id = $1 AND principal = $2 AND (
        a.runtime_job_id::text = $3 OR EXISTS (
            SELECT 1 FROM artifact_attempts t
            WHERE t.artifact_id = a.id AND t.tenant_id = $1 AND t.principal = $2 AND t.run_id = $3
        )
    )
),
rates AS (
    SELECT unit_kind, effective_day, recorded_at, currency, price_micros
    FROM unit_prices WHERE tenant_id = $1
)
SELECT jsonb_build_object(
    'version', 1, 'tenant_id', $1::text, 'principal', $2::text, 'run_id', $3::text,
    'last_hash', encode($5::bytea, 'hex'),
    'calls', coalesce((SELECT jsonb_agg(to_jsonb(calls) ORDER BY seq) FROM calls), '[]'::jsonb),
    'artifacts', coalesce((SELECT jsonb_agg(to_jsonb(outputs) ORDER BY id) FROM outputs), '[]'::jsonb),
    'prices', coalesce((SELECT jsonb_agg(to_jsonb(rates) ORDER BY unit_kind, effective_day) FROM rates), '[]'::jsonb)
)
WHERE (SELECT count(*) = $4 AND max(seq) = $4
       AND bool_or(seq = $4 AND hash = encode($5, 'hex')) FROM calls)
