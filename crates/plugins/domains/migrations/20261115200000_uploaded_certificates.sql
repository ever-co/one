-- Spec 027 / H06 decision 9: a certificate a workspace uploads (source `uploaded`)
-- warns 30, 14 and 7 days before it ends, and when it ends. `warned_days` is the last threshold
-- warned (0 once it ended; NULL: none yet); a new upload clears it.
ALTER TABLE p_domains.certificates ADD COLUMN warned_days INTEGER;
