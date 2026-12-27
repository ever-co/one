-- A workspace's observability settings (spec 037 / H16 decision 21): how its `request`
-- records keep the client's address. A workspace without a row is `anonymised`.
CREATE TABLE IF NOT EXISTS p_observe.settings (
    workspace_id   TEXT        PRIMARY KEY,
    client_address TEXT        NOT NULL DEFAULT 'anonymised'
                               CHECK (client_address IN ('anonymised', 'full', 'off')),
    updated_by     TEXT,
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
