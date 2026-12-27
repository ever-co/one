-- How many times `accounts.prune` tried to erase a connection's credential and failed (spec 081).
-- At three (three daily passes in a row) the connection shows
-- `credential.erase_failing` to anyone who can read it, a pending one is listed, and one
-- `accounts.erase_failing` event and audit row go out. A number, never a credential value.
ALTER TABLE p_accounts.connections
    ADD COLUMN IF NOT EXISTS erase_failures INTEGER NOT NULL DEFAULT 0;
