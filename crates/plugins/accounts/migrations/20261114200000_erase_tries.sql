-- When `accounts.prune` last tried to erase a connection's credential and failed (spec 081).
-- A prune pass takes the connections never tried, then those tried longest ago, and
-- tries each once, so rows whose erase keeps failing never hide the rest; the next pass starts
-- with the ones tried longest ago. Empty until an erase fails. No credential value here either.
ALTER TABLE p_accounts.connections ADD COLUMN IF NOT EXISTS erase_tried_at TIMESTAMPTZ;
