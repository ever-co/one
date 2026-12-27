-- What each place says it carries out in place on adopted things now (spec 080):
-- the verbs by item kind, and what its owner allows (`off`, `read`, `control`; empty when
-- its agent does not say). Written from the place's scans and from its answers to its alias map.
-- A place of a source whose verbs are the source's own has no row, and nothing is filtered by it.
-- The tenant column is `workspace_id`, like every table's; the place's own columns are named apart
-- from the adoptions' (`place_kind`, `place_id`), so an adoption's view reads its place's row with
-- a subquery that names the adoptions table for its workspace (`adoptions.workspace_id`).
CREATE TABLE IF NOT EXISTS p_discovery.place_offers (
    workspace_id TEXT        NOT NULL,
    place_kind   TEXT        NOT NULL,
    place_id     TEXT        NOT NULL,
    allows       TEXT        NOT NULL DEFAULT '',
    -- `{ "<kind>": ["<verb>", …] }`, bounded when it is written.
    offered      JSONB       NOT NULL DEFAULT '{}',
    said_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, place_kind, place_id)
);

-- Why the adoption's place would not take it into its alias map, as the place said it:
-- the place keeps the rest of its map, and only this adoption's verbs are refused.
-- NULL while the place takes it (or has not been handed it since).
ALTER TABLE p_discovery.adoptions ADD COLUMN IF NOT EXISTS place_refused TEXT;
ALTER TABLE p_discovery.adoptions ADD COLUMN IF NOT EXISTS place_refused_at TIMESTAMPTZ;
