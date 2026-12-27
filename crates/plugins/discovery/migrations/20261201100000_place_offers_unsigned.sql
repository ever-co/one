-- Why a place whose owner allows reading or control offers nothing at all (spec 025 decision 14,
-- spec 080 decision 23): its agent has not pinned this platform's command key (it has no
-- certificate from it yet), so it cannot tell that a request comes from this platform and takes
-- no alias map. The platform then says so next to every verb the owner allows, instead of only
-- saying the agent cannot do them there. Expand only; false for every place that never said it.
ALTER TABLE p_discovery.place_offers ADD COLUMN IF NOT EXISTS unsigned BOOLEAN NOT NULL DEFAULT false;
