CREATE INDEX jobs_output_completion_idx ON jobs (updated_at, id)
    WHERE state = 'succeeded' AND outcome IS NOT NULL;

CREATE VIEW output_completion_feed AS
SELECT id, tenant_id, subject, updated_at AS completed_at, starts_with(outcome, '{') AS is_extraction
FROM jobs WHERE state = 'succeeded' AND outcome IS NOT NULL;

COMMENT ON TABLE jobs IS
    'Durable job state. The runtime owns every transition and publishes output metadata through the completion feed.';
