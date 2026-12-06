-- Completion metadata remains available after job payload and evidence retention.
CREATE TABLE runtime_output_completions (
    id UUID PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    subject TEXT,
    completed_at TIMESTAMPTZ NOT NULL,
    is_extraction BOOLEAN NOT NULL
);

CREATE INDEX runtime_output_completions_page_idx ON runtime_output_completions (completed_at, id);

CREATE FUNCTION runtime_capture_output_completion() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO runtime_output_completions (id, tenant_id, subject, completed_at, is_extraction)
    VALUES (NEW.id, NEW.tenant_id, NEW.subject, NEW.updated_at, starts_with(NEW.outcome, '{'))
    ON CONFLICT (id) DO NOTHING;
    RETURN NEW;
END;
$$;

CREATE TRIGGER runtime_output_completion
AFTER INSERT OR UPDATE OF state, outcome ON jobs FOR EACH ROW
WHEN (NEW.state = 'succeeded' AND NEW.outcome IS NOT NULL)
EXECUTE FUNCTION runtime_capture_output_completion();

INSERT INTO runtime_output_completions (id, tenant_id, subject, completed_at, is_extraction)
SELECT id, tenant_id, subject, completed_at, is_extraction FROM output_completion_feed;

CREATE OR REPLACE VIEW output_completion_feed AS
SELECT id, tenant_id, subject, completed_at, is_extraction FROM runtime_output_completions;
