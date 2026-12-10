-- Order the completion feed by transaction, not by a wall-clock timestamp
-- captured before the writer commits. A slow UPDATE can commit after a later
-- timestamp, so a timestamp cursor can skip it permanently.
--
-- Rows copied from the previous feed share the migration's transaction id,
-- which sorts before every completion written after this migration.
ALTER TABLE runtime_output_completions
    ADD COLUMN writer_xid xid8 NOT NULL DEFAULT pg_current_xact_id();

DROP INDEX runtime_output_completions_page_idx;
CREATE INDEX runtime_output_completions_cursor_idx
    ON runtime_output_completions (writer_xid, id);

CREATE OR REPLACE VIEW output_completion_feed AS
SELECT id, tenant_id, subject, completed_at, is_extraction, writer_xid
FROM runtime_output_completions;
