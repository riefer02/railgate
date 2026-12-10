-- The operations sampler counts jobs by state and scans undecided approvals
-- every ten seconds. Without these, both queries grow with retained history.
CREATE INDEX jobs_state_idx ON jobs (state);
CREATE INDEX approval_requests_expires_at_idx ON approval_requests (expires_at);
