-- Refusal and escalation are outcomes, not failures. A refusal has no produced
-- artifact, but it still belongs in the outcome record so the eval loop can
-- score it. `billing_unit` is deliberately neutral: NULL means "not billable";
-- any chargeable unit is named by the caller, never inferred from the status.
ALTER TABLE artifacts DROP CONSTRAINT artifacts_status_check;
ALTER TABLE artifacts ADD CONSTRAINT artifacts_status_check
    CHECK (status IN ('produced', 'failed', 'refused', 'escalated'));

ALTER TABLE artifacts ADD COLUMN billing_unit TEXT
    CHECK (billing_unit IS NULL OR billing_unit ~ '^[a-z][a-z0-9_.:-]{0,63}$');

COMMENT ON COLUMN artifacts.billing_unit IS
    'Neutral billable unit chosen by the caller. NULL means not billable. '
    'Prices, currency, and settlement policy belong to the caller, not this row.';
