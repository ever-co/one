-- A closed paid period's credit draw is passed to the provider as invoice credit by a job after
-- the close commits (never inside the ledger's lock), once, with the period as its reference.
ALTER TABLE p_billing.periods ADD COLUMN IF NOT EXISTS paid BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE p_billing.periods ADD COLUMN IF NOT EXISTS credit_passed_at TIMESTAMPTZ;
CREATE INDEX IF NOT EXISTS periods_credit_to_pass ON p_billing.periods (closed_at)
    WHERE paid AND credit_drawn_minor > 0 AND credit_passed_at IS NULL;
