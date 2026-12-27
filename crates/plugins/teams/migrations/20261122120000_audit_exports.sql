-- Spec 044 / H23 decision 24: a team's scheduled audit export. Each UTC day that has ended
-- is written once, after 02:00 UTC, as `audit/<team>/<day>.jsonl.zst` with a manifest
-- `audit/<team>/<day>.manifest.json` that names the hash of the day before's manifest, so a
-- deleted or edited day breaks the chain. One schedule a team; `destination` names where
-- (`{"kind": "platform"}`: the installation's object store).
CREATE TABLE IF NOT EXISTS p_teams.audit_exports (
    id                   TEXT        PRIMARY KEY,
    workspace_id         TEXT        NOT NULL UNIQUE,
    destination          JSONB       NOT NULL,
    format               TEXT        NOT NULL DEFAULT 'jsonl.zst',
    created_by           TEXT        NOT NULL,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The first and last day written, and the last one's manifest hash (the next day's manifest
    -- names it).
    first_day            DATE,
    last_day             DATE,
    last_manifest_sha256 TEXT,
    last_run_at          TIMESTAMPTZ,
    -- Why the last run failed; NULL once a run succeeds.
    last_error           TEXT
);
