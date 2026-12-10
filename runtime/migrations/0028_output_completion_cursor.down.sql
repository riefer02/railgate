-- A view cannot be replaced with fewer columns, so drop and recreate.
DROP VIEW output_completion_feed;
CREATE VIEW output_completion_feed AS
SELECT id, tenant_id, subject, completed_at, is_extraction
FROM runtime_output_completions;

DROP INDEX runtime_output_completions_cursor_idx;
CREATE INDEX runtime_output_completions_page_idx
    ON runtime_output_completions (completed_at, id);

ALTER TABLE runtime_output_completions
    DROP COLUMN writer_xid;
