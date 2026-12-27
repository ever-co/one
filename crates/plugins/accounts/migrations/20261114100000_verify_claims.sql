-- The nightly re-verify claims a connection before it calls the provider (spec 081):
-- `accounts.verify_all` sets this column on one row at a time, with the row
-- locked and rows locked by another run skipped, so two runs (on one server or on several) never
-- verify the same connection at once. A claim lapses after ten minutes, longer than a run's four, so
-- a run that stopped or crashed leaves nothing blocked for long. No credential value here either.
ALTER TABLE p_accounts.connections ADD COLUMN IF NOT EXISTS verify_claimed_at TIMESTAMPTZ;
