-- When the oldest run above a run began (spec 082 / H61): its parent, theirs, a replay's
-- original. A replay or a child run holds what those runs' steps were handed, so it counts from
-- that start for the values its steps may hold, and starts within seven days of it.
SET LOCAL lock_timeout = '5s';

ALTER TABLE p_flows.runs ADD COLUMN IF NOT EXISTS origin_at TIMESTAMPTZ;

-- The runs recorded before: each one's runs above it, up its parents and originals.
WITH RECURSIVE above (id, up, at, depth) AS (
    SELECT id, coalesce(parent_run, replay_of), NULL::timestamptz, 0
      FROM p_flows.runs
     WHERE parent_run IS NOT NULL OR replay_of IS NOT NULL
    UNION ALL
    SELECT a.id, coalesce(r.parent_run, r.replay_of), coalesce(r.started_at, r.created_at), a.depth + 1
      FROM above a JOIN p_flows.runs r ON r.id = a.up
     WHERE a.depth < 64
)
UPDATE p_flows.runs t SET origin_at = o.at
  FROM (SELECT id, min(at) AS at FROM above WHERE depth > 0 GROUP BY id) o
 WHERE t.id = o.id AND t.origin_at IS NULL;
