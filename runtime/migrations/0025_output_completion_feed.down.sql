COMMENT ON TABLE jobs IS
    'Durable job state. The runtime owns every transition; the gateway never reads this table.';
DROP VIEW output_completion_feed;
DROP INDEX jobs_output_completion_idx;
