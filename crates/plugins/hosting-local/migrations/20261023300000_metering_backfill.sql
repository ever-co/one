-- Serving time is metered from when metering arrived, never retroactively: every site already
-- serving starts its meter now (a site deployed later starts at its deploy).
UPDATE p_hosting_local.sites SET metered_until = now() WHERE metered_until IS NULL;
