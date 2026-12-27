-- The probes that have looked at each place (spec 080). A probe's
-- first look at a place that was scanned before (it failed or was skipped on the place's first
-- scan, or it came with an agent upgrade) records what was already there and tells nobody, as a
-- place's first scan does. A probe is added by the first scan that ran it `ok` at the place, and
-- is never removed; the probe of a stored item counts as having looked too. Expand only. Filled
-- from what is stored (every stored item's probe and every probe a kept scan ran `ok`), so a
-- place scanned before this migration tells what it told before.
CREATE TABLE IF NOT EXISTS p_discovery.place_probes (
    workspace_id TEXT        NOT NULL,
    source_kind  TEXT        NOT NULL,
    source_id    TEXT        NOT NULL,
    probe        TEXT        NOT NULL,
    since        TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, source_kind, source_id, probe)
);

INSERT INTO p_discovery.place_probes (workspace_id, source_kind, source_id, probe)
SELECT DISTINCT workspace_id, source_kind, source_id, probe
  FROM p_discovery.items
ON CONFLICT DO NOTHING;

INSERT INTO p_discovery.place_probes (workspace_id, source_kind, source_id, probe)
SELECT DISTINCT s.workspace_id, s.source_kind, s.source_id, p.report ->> 'id'
  FROM p_discovery.scans s
 CROSS JOIN LATERAL jsonb_array_elements(
           CASE WHEN jsonb_typeof(s.probes) = 'array' THEN s.probes ELSE '[]'::jsonb END
       ) AS p(report)
 WHERE p.report ->> 'status' = 'ok' AND p.report ->> 'id' IS NOT NULL
ON CONFLICT DO NOTHING;
