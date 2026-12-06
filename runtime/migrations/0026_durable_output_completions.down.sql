DO $$
BEGIN
    LOCK TABLE jobs IN SHARE MODE;
    IF EXISTS (
        SELECT 1 FROM runtime_output_completions c
        WHERE NOT EXISTS (
            SELECT 1 FROM jobs j WHERE j.id = c.id AND j.state = 'succeeded' AND j.outcome IS NOT NULL
        )
    ) THEN
        RAISE EXCEPTION 'completion feed rollback would remove the only retained completion metadata';
    END IF;
    DROP TRIGGER runtime_output_completion ON jobs;
    DROP FUNCTION runtime_capture_output_completion();
    CREATE OR REPLACE VIEW output_completion_feed AS
    SELECT id, tenant_id, subject, updated_at AS completed_at, starts_with(outcome, '{') AS is_extraction
    FROM jobs WHERE state = 'succeeded' AND outcome IS NOT NULL;
    DROP TABLE runtime_output_completions;
END;
$$;
