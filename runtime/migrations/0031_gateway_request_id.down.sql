DROP INDEX IF EXISTS jobs_gateway_request_idx;

ALTER TABLE jobs
    DROP COLUMN IF EXISTS gateway_request_id;
