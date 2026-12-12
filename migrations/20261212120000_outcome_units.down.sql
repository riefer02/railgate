-- A refusal or escalation has no `produced` semantics to preserve, so folding
-- it back into `failed` is the reversible choice.
UPDATE artifacts SET status = 'failed' WHERE status IN ('refused', 'escalated');
ALTER TABLE artifacts DROP COLUMN billing_unit;
ALTER TABLE artifacts DROP CONSTRAINT artifacts_status_check;
ALTER TABLE artifacts ADD CONSTRAINT artifacts_status_check
    CHECK (status IN ('produced', 'failed'));
