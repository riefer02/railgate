-- Adapters project transient outputs into this rule contract. Verdict storage
-- and evidence sampling are independent of the output shape.
CREATE FUNCTION quality_output_is_valid(output JSONB) RETURNS BOOLEAN
LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE
        WHEN jsonb_typeof(output) IS DISTINCT FROM 'object' THEN false
        WHEN output ? 'fields' THEN
            CASE WHEN jsonb_typeof(output->'fields') IS DISTINCT FROM 'object' THEN false
            ELSE output = jsonb_build_object('fields', output->'fields')
              AND (SELECT count(*) FROM jsonb_object_keys(output->'fields')) BETWEEN 1 AND 8
              AND NOT EXISTS (
                  SELECT 1 FROM jsonb_each(output->'fields') AS field(name, value)
                  WHERE name !~ '^[A-Za-z0-9_]{1,32}$'
                    OR jsonb_typeof(value) IN ('array', 'object')
              )
            END
        ELSE coalesce(jsonb_typeof(output->'summary') = 'string'
            AND length(btrim(output->>'summary')) BETWEEN 1 AND 128
            AND output->>'summary' !~ '[[:cntrl:]]', false)
    END;
$$;

CREATE OR REPLACE FUNCTION score_quality_day(target_tenant TEXT, target_day DATE, observations JSONB)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    output_count BIGINT;
    sampling_seed UUID;
BEGIN
    IF NOT isfinite(target_day) OR target_day >= (now() AT TIME ZONE 'UTC')::date THEN
        RAISE EXCEPTION 'quality scoring requires a closed UTC day' USING ERRCODE = '22023';
    END IF;
    SELECT count(*) INTO output_count FROM artifacts
    WHERE tenant_id = target_tenant AND status = 'produced'
      AND produced_at >= (target_day::timestamp AT TIME ZONE 'UTC')
      AND produced_at < ((target_day + 1)::timestamp AT TIME ZONE 'UTC');

    IF jsonb_array_length(observations) <> output_count OR output_count <> (
        SELECT count(DISTINCT a.id) FROM jsonb_array_elements(observations) o
        JOIN artifacts a ON a.id = (o->>'artifact_id')::uuid
        WHERE a.tenant_id = target_tenant AND a.status = 'produced'
          AND a.produced_at >= (target_day::timestamp AT TIME ZONE 'UTC')
          AND a.produced_at < ((target_day + 1)::timestamp AT TIME ZONE 'UTC')
    ) THEN
        RAISE EXCEPTION 'observations must cover the closed output set once' USING ERRCODE = '22023';
    END IF;

    INSERT INTO quality_days (tenant_id, day, outputs)
    VALUES (target_tenant, target_day, output_count) RETURNING seed INTO sampling_seed;

    INSERT INTO quality_verdicts (tenant_id, day, artifact_id, stage, verdict, reason, reviewer)
    SELECT target_tenant, target_day, (o->>'artifact_id')::uuid, 'rules',
        CASE WHEN checks.ok THEN 'pass' ELSE 'fail' END,
        CASE WHEN checks.ok THEN 'well_formed' ELSE 'malformed_output' END, 'rules-v1'
    FROM jsonb_array_elements(observations) o
    CROSS JOIN LATERAL (SELECT quality_output_is_valid(o->'output') AS ok) checks;

    WITH sampled AS (
        SELECT o FROM jsonb_array_elements(observations) o
        ORDER BY md5(sampling_seed::text || ':evidence:' || (o->>'artifact_id'))
        LIMIT (output_count + 9) / 10
    )
    INSERT INTO quality_verdicts (tenant_id, day, artifact_id, stage, verdict, reason, reviewer)
    SELECT target_tenant, target_day, (o->>'artifact_id')::uuid, 'evidence',
        CASE WHEN checks.ok THEN 'pass' ELSE 'fail' END,
        CASE WHEN checks.ok THEN 'ledger_refs_match' ELSE 'unsupported_evidence' END, 'evidence-v1'
    FROM sampled
    CROSS JOIN LATERAL (
        SELECT CASE WHEN jsonb_typeof(o->'evidence_refs') <> 'array' THEN false
            ELSE jsonb_array_length(o->'evidence_refs') > 0 AND NOT EXISTS (
                SELECT 1 FROM jsonb_array_elements_text(o->'evidence_refs') ref
                WHERE NOT EXISTS (
                    SELECT 1 FROM artifact_attempts t
                    WHERE t.artifact_id = (o->>'artifact_id')::uuid AND t.tenant_id = target_tenant
                      AND t.decision = 'allow' AND t.ledger_id::text = ref
                )
            ) END AS ok
    ) checks;

    WITH ranked AS (
        SELECT r.artifact_id,
            row_number() OVER (ORDER BY
                a.cost_micros * CASE WHEN r.verdict = 'fail' THEN 10
                    WHEN e.verdict = 'fail' THEN 9 WHEN e.verdict IS NULL THEN 5 ELSE 1 END DESC,
                r.artifact_id) AS priority_rank,
            row_number() OVER (ORDER BY md5(sampling_seed::text || ':random:' || r.artifact_id::text),
                               r.artifact_id) AS random_rank
        FROM quality_verdicts r JOIN artifact_costs a ON a.id = r.artifact_id
        LEFT JOIN quality_verdicts e ON e.tenant_id = r.tenant_id AND e.day = r.day
            AND e.artifact_id = r.artifact_id AND e.stage = 'evidence'
        WHERE r.tenant_id = target_tenant AND r.day = target_day AND r.stage = 'rules'
    )
    INSERT INTO quality_human_sample (tenant_id, day, artifact_id, priority_slice, random_slice)
    SELECT target_tenant, target_day, artifact_id, priority_rank <= 15, random_rank <= 15
    FROM ranked WHERE priority_rank <= 15 OR random_rank <= 15;
END;
$$;
