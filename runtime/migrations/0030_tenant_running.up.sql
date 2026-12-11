-- The claim used to count `running` rows per tenant on every attempt, and its
-- candidate query walked the whole queued backlog when every tenant was full
-- (ADR 0019: 1.9 us per queued row, 172 ms p50 at 100k rows). A counter per
-- tenant turns both into a lookup.
--
-- A trigger owns the counter, not the Rust callers: every state path
-- (transition, retry, cancel, lease requeue, retention delete) already writes
-- `jobs`, and a path added later cannot forget to adjust a trigger. The source
-- of truth remains `jobs`; `reconcile_slots` repairs this table from it.
CREATE TABLE tenant_running (
    tenant_id TEXT PRIMARY KEY,
    running INTEGER NOT NULL DEFAULT 0 CHECK (running >= 0),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Every tenant that owns a job gets a row, so a tenant with only queued work is
-- not invisible to the claim. Tenants with no row are skipped by design.
INSERT INTO tenant_running (tenant_id, running)
SELECT tenant_id, count(*) FILTER (WHERE state = 'running')::int
FROM jobs
GROUP BY tenant_id;

-- The claim asks each tenant with capacity for its oldest queued job. This is
-- the index that makes that one index probe per tenant instead of a backlog scan.
CREATE INDEX jobs_tenant_claimable_idx
    ON jobs (tenant_id, created_at, id)
    WHERE state = 'queued';

CREATE FUNCTION runtime_track_tenant_running()
RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    delta INTEGER;
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.state = 'running' THEN
            UPDATE tenant_running
            SET running = GREATEST(running - 1, 0), updated_at = now()
            WHERE tenant_id = OLD.tenant_id;
        END IF;
        RETURN OLD;
    END IF;

    IF TG_OP = 'UPDATE' AND NEW.tenant_id IS DISTINCT FROM OLD.tenant_id THEN
        -- A move would need both counters adjusted atomically. Nothing updates
        -- tenant_id today; refusing is cheaper than a silent drift.
        RAISE EXCEPTION 'jobs.tenant_id is immutable';
    END IF;

    IF TG_OP = 'INSERT' THEN
        IF NEW.state <> 'running' THEN
            RETURN NEW;
        END IF;
        INSERT INTO tenant_running (tenant_id, running) VALUES (NEW.tenant_id, 1)
        ON CONFLICT (tenant_id) DO UPDATE
            SET running = tenant_running.running + 1, updated_at = now();
        RETURN NEW;
    END IF;

    -- The column may be in the SET list without changing value; only a real
    -- transition between `running` and another state moves the counter.
    delta := (NEW.state = 'running')::int - (OLD.state = 'running')::int;
    IF delta = 0 THEN
        RETURN NEW;
    END IF;

    IF delta > 0 THEN
        INSERT INTO tenant_running (tenant_id, running) VALUES (NEW.tenant_id, 1)
        ON CONFLICT (tenant_id) DO UPDATE
            SET running = tenant_running.running + 1, updated_at = now();
    ELSE
        UPDATE tenant_running
        SET running = GREATEST(running - 1, 0), updated_at = now()
        WHERE tenant_id = NEW.tenant_id;
    END IF;

    RETURN NEW;
END;
$$;

CREATE TRIGGER runtime_tenant_running
AFTER INSERT OR UPDATE OF state OR DELETE ON jobs
FOR EACH ROW EXECUTE FUNCTION runtime_track_tenant_running();
