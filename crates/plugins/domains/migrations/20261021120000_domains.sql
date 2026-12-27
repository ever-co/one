-- Domains a team brings (Zero 052, R82). The challenge is stored as issued; the platform
-- only ever looks it up and never writes anyone's DNS.
CREATE TABLE IF NOT EXISTS p_domains.domains (
    id              TEXT        PRIMARY KEY,
    workspace_id    TEXT        NOT NULL,
    name            TEXT        NOT NULL,
    -- pending | verifying | verified | failed
    status          TEXT        NOT NULL DEFAULT 'pending',
    -- dns-txt | dns-cname
    method          TEXT        NOT NULL,
    record_name     TEXT        NOT NULL,
    record_value    TEXT        NOT NULL,
    verified_at     TIMESTAMPTZ,
    last_checked_at TIMESTAMPTZ,
    created_by      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);
-- A verified name belongs to one team in the installation.
CREATE UNIQUE INDEX IF NOT EXISTS domains_verified_once ON p_domains.domains (name)
    WHERE status = 'verified';
CREATE INDEX IF NOT EXISTS domains_due ON p_domains.domains (status, last_checked_at);

-- Which projects answer on a domain. `committed`: the registry entry carries it.
CREATE TABLE IF NOT EXISTS p_domains.attachments (
    domain_id    TEXT        NOT NULL REFERENCES p_domains.domains(id) ON DELETE CASCADE,
    project_id   TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    committed    BOOLEAN     NOT NULL DEFAULT false,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (domain_id, project_id)
);
CREATE INDEX IF NOT EXISTS attachments_project ON p_domains.attachments (project_id);
