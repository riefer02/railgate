-- The gateway stamps every proxied request with `x-request-id`. Persisting it on
-- the job ties gateway admission evidence to runtime execution evidence with
-- one id, without the gateway reading this table or the runtime reading the
-- ledger (ADR 0008, ADR 0023).
--
-- Internal correlation only: the public job view does not expose it.
ALTER TABLE jobs
    ADD COLUMN gateway_request_id TEXT
        CHECK (gateway_request_id IS NULL
               OR (length(gateway_request_id) BETWEEN 1 AND 128
                   AND gateway_request_id ~ '^[[:graph:]]+$'));

-- Forensics looks up a job by the request id an operator already has. Scoped
-- by tenant because every read path is.
CREATE INDEX jobs_gateway_request_idx
    ON jobs (tenant_id, gateway_request_id)
    WHERE gateway_request_id IS NOT NULL;

COMMENT ON COLUMN jobs.gateway_request_id IS
    'The gateway x-request-id that admitted this job. Correlation only; not part of the API response.';
