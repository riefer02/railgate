-- Install in the target database. Grant the writer role only to the dedicated
-- PostgREST authenticator. The runtime database does not connect here.
BEGIN;
CREATE ROLE railgate_note_writer NOLOGIN;
CREATE ROLE railgate_note_auditor NOLOGIN;
CREATE SCHEMA note_data;
CREATE SCHEMA note_api;
REVOKE ALL ON SCHEMA note_data, note_api FROM PUBLIC;

CREATE TABLE note_data.records (
    tenant_id TEXT NOT NULL,
    customer_id TEXT NOT NULL,
    id UUID NOT NULL,
    PRIMARY KEY (tenant_id, customer_id, id)
);

-- This is the target's own grant. Disabling it or changing its expiry takes
-- effect on the next dispatch even if the runtime still holds an approval.
CREATE TABLE note_data.grants (
    tenant_id TEXT NOT NULL,
    customer_id TEXT NOT NULL,
    record_id UUID NOT NULL,
    subject TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    PRIMARY KEY (tenant_id, customer_id, record_id, subject),
    FOREIGN KEY (tenant_id, customer_id, record_id) REFERENCES note_data.records
);

-- The write and its receipt are one row and commit together. The caller's
-- note_id also prevents duplication after restore and re-admission under a new job.
CREATE TABLE note_data.review_notes (
    tenant_id TEXT NOT NULL,
    customer_id TEXT NOT NULL,
    note_id UUID NOT NULL,
    record_id UUID NOT NULL,
    subject TEXT NOT NULL,
    job_id UUID NOT NULL,
    action_id TEXT NOT NULL UNIQUE,
    payload_hash TEXT NOT NULL CHECK (payload_hash ~ '^[0-9a-f]{64}$'),
    text_hash TEXT NOT NULL CHECK (text_hash ~ '^[0-9a-f]{64}$'),
    body TEXT NOT NULL CHECK (octet_length(body) BETWEEN 1 AND 2048),
    committed_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (tenant_id, customer_id, note_id),
    FOREIGN KEY (tenant_id, customer_id, record_id) REFERENCES note_data.records
);

CREATE VIEW note_data.receipts AS
SELECT note_id, record_id, tenant_id, customer_id, subject, job_id, action_id,
       payload_hash, text_hash, committed_at
FROM note_data.review_notes;

CREATE FUNCTION note_api.create_review_note(record_id UUID, note_id UUID, text TEXT)
RETURNS JSONB LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path = pg_catalog AS $$
#variable_conflict use_column
DECLARE
    claims JSONB := nullif(current_setting('request.jwt.claims', true), '')::jsonb;
    receipt note_data.receipts%ROWTYPE;
    authenticated_at BIGINT;
    expiration BIGINT;
    grant_expires_at TIMESTAMPTZ;
BEGIN
    IF (claims->>'iss' = 'railgate-note-authority' AND claims->>'aud' = 'railgate-record-notes'
        AND claims->>'role' = 'railgate_note_writer' AND claims->>'scope' = 'records:note:write'
        AND claims->>'tenant' <> '' AND claims->>'customer' <> '' AND claims->>'sub' <> ''
        AND claims->>'record_id' = $1::text AND claims->>'note_id' = $2::text
        AND octet_length($3) BETWEEN 1 AND 2048 AND btrim($3) <> ''
        AND claims->>'text_hash' = encode(sha256(convert_to($3, 'UTF8')), 'hex')
        AND claims->>'payload_hash' ~ '^[0-9a-f]{64}$'
        AND claims->>'action_id' = (claims->>'job_id') || ':job:0:' || (claims->>'payload_hash')
        AND claims->>'exp' ~ '^[0-9]{1,12}$' AND claims->>'iat' ~ '^[0-9]{1,12}$') IS NOT TRUE THEN
        RAISE EXCEPTION 'record note grant does not match the request' USING ERRCODE = '42501';
    END IF;
    authenticated_at := (claims->>'iat')::bigint;
    expiration := (claims->>'exp')::bigint;
    IF expiration - authenticated_at NOT BETWEEN 1 AND 30
        OR authenticated_at > extract(epoch FROM clock_timestamp()) + 5 THEN
        RAISE EXCEPTION 'record note grant lifetime is invalid' USING ERRCODE = '42501';
    END IF;

    -- Serialize revocation with dispatch and recheck the clock after lock wait.
    SELECT g.expires_at INTO grant_expires_at FROM note_data.grants g
    WHERE (g.tenant_id, g.customer_id, g.record_id, g.subject) =
          (claims->>'tenant', claims->>'customer', $1, claims->>'sub')
      AND g.revoked_at IS NULL FOR SHARE;
    IF NOT FOUND OR expiration <= extract(epoch FROM clock_timestamp())
        OR grant_expires_at <= clock_timestamp() THEN
        RAISE EXCEPTION 'record note grant is expired or revoked' USING ERRCODE = '42501';
    END IF;

    INSERT INTO note_data.review_notes (tenant_id, customer_id, note_id, record_id,
        subject, job_id, action_id, payload_hash, text_hash, body)
    VALUES (claims->>'tenant', claims->>'customer', $2, $1, claims->>'sub',
        (claims->>'job_id')::uuid, claims->>'action_id', claims->>'payload_hash',
        claims->>'text_hash', $3)
    ON CONFLICT DO NOTHING;

    IF expiration <= extract(epoch FROM clock_timestamp()) OR grant_expires_at <= clock_timestamp() THEN
        RAISE EXCEPTION 'record note grant expired while waiting' USING ERRCODE = '42501';
    END IF;

    SELECT r.note_id, r.record_id, r.tenant_id, r.customer_id, r.subject, r.job_id,
           r.action_id, r.payload_hash, r.text_hash, r.committed_at
    INTO receipt FROM note_data.receipts r
    WHERE (r.tenant_id, r.customer_id, r.note_id) = (claims->>'tenant', claims->>'customer', $2);
    IF NOT FOUND OR (receipt.action_id, receipt.record_id, receipt.subject, receipt.payload_hash, receipt.text_hash)
        IS DISTINCT FROM (claims->>'action_id', $1, claims->>'sub', claims->>'payload_hash', claims->>'text_hash') THEN
        RAISE EXCEPTION 'record note identifier already belongs to another action' USING ERRCODE = '23505';
    END IF;
    RETURN to_jsonb(receipt);
END;
$$;

REVOKE ALL ON FUNCTION note_api.create_review_note(UUID, UUID, TEXT) FROM PUBLIC;
GRANT USAGE ON SCHEMA note_api TO railgate_note_writer;
GRANT EXECUTE ON FUNCTION note_api.create_review_note(UUID, UUID, TEXT) TO railgate_note_writer;
GRANT USAGE ON SCHEMA note_data TO railgate_note_auditor;
GRANT SELECT ON note_data.receipts TO railgate_note_auditor;
COMMIT;
