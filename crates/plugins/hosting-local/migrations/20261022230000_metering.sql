-- Serving time is metered from here (D18): the instant up to which this environment's serving
-- has been published as `hosting.serving`.
ALTER TABLE p_hosting_local.sites ADD COLUMN IF NOT EXISTS metered_until TIMESTAMPTZ;
