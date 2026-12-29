-- A consumed code stays consumed through restarts. One administrator per
-- node, with one account-level budget independent of the caller address.
ALTER TABLE gtw_recovery ADD COLUMN used_at BIGINT;
ALTER TABLE gtw_enrollment ADD COLUMN recovery_since BIGINT;
ALTER TABLE gtw_enrollment ADD COLUMN recovery_attempts INTEGER NOT NULL DEFAULT 0;
-- A host reset permanently closes this store to the original setup pipe.
ALTER TABLE gtw_enrollment ADD COLUMN reset_at BIGINT;
