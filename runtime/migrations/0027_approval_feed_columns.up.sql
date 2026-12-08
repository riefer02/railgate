-- Pin the approval feed to the columns the reader uses. `SELECT *` silently
-- grows the view with every future column.
CREATE OR REPLACE VIEW approval_feed AS
SELECT id, event_id, writer_xid, tenant_id, approval_id, job_id, kind,
       occurred_at, detail
FROM runtime_evidence
WHERE approval_id IS NOT NULL WITH LOCAL CHECK OPTION;
