-- Historical manual registrations can be ambiguous. The observer reports
-- these and coordinates new registrations with the CLI via a job lock.
CREATE INDEX artifacts_produced_runtime_job_idx ON artifacts (tenant_id, runtime_job_id)
    WHERE status = 'produced' AND runtime_job_id IS NOT NULL;
