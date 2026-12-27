-- Spec 034 / H13 decision 21: a key rotation's next key, sealed like the current
-- one (associated data `volumes:<resource_id>:<key_next_version>`), kept beside it until the
-- node has added it to the volume and removed the old.
ALTER TABLE p_volumes.volumes
    ADD COLUMN IF NOT EXISTS key_next_sealed TEXT,
    ADD COLUMN IF NOT EXISTS key_next_version INT;
ALTER TABLE p_volumes.volumes DROP CONSTRAINT IF EXISTS volumes_key_next_check;
ALTER TABLE p_volumes.volumes ADD CONSTRAINT volumes_key_next_check
    CHECK ((key_next_sealed IS NULL) = (key_next_version IS NULL)
           AND (key_next_version IS NULL OR key_next_version > key_version));
