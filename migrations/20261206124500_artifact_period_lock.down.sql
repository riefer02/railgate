DROP FUNCTION score_quality_day(TEXT, DATE, JSONB);
ALTER FUNCTION score_quality_day_inner(TEXT, DATE, JSONB) RENAME TO score_quality_day;
DROP FUNCTION lock_artifact_period(TEXT, BOOLEAN);
