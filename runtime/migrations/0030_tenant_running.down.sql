DROP TRIGGER runtime_tenant_running ON jobs;
DROP FUNCTION runtime_track_tenant_running();
DROP INDEX jobs_tenant_claimable_idx;
DROP TABLE tenant_running;
