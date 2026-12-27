-- Spec 034 / H13 decision 10: the usage level a volume last reached (0, 80 or 95
-- per cent of its size), so `volume.usage_high` and `volume.full` fire once per crossing.
ALTER TABLE p_volumes.volumes
    ADD COLUMN IF NOT EXISTS usage_level SMALLINT NOT NULL DEFAULT 0;
ALTER TABLE p_volumes.volumes DROP CONSTRAINT IF EXISTS volumes_usage_level_check;
ALTER TABLE p_volumes.volumes ADD CONSTRAINT volumes_usage_level_check
    CHECK (usage_level IN (0, 80, 95));
