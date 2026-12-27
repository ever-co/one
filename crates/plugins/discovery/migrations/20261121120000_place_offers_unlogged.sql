-- Why a place whose owner allows control offers none of its changes:
-- its agent has no usable state directory to log each change in. The platform then names
-- the state directory next to the verbs it does not offer, instead of only saying the agent cannot
-- do them there. Expand only; false for every place that never said it.
ALTER TABLE p_discovery.place_offers ADD COLUMN IF NOT EXISTS unlogged BOOLEAN NOT NULL DEFAULT false;
