CREATE FUNCTION lock_artifact_period(target_tenant TEXT, closing BOOLEAN)
RETURNS void LANGUAGE sql AS $$
    SELECT CASE WHEN closing
        THEN pg_advisory_xact_lock(hashtextextended(target_tenant, 83103))
        ELSE pg_advisory_xact_lock_shared(hashtextextended(target_tenant, 83103))
    END;
$$;

ALTER FUNCTION score_quality_day(TEXT, DATE, JSONB) RENAME TO score_quality_day_inner;

CREATE FUNCTION score_quality_day(target_tenant TEXT, target_day DATE, observations JSONB)
RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM lock_artifact_period(target_tenant, true);
    PERFORM score_quality_day_inner(target_tenant, target_day, observations);
END;
$$;
