-- Spec 027 / H06 decision 10c: which workloads have the certificate of a host
-- written into their process files, so a renewal of it sends their scopes again.
CREATE TABLE p_domains.delivered (
    workspace_id   TEXT        NOT NULL,
    environment_id TEXT        NOT NULL,
    resource_id    TEXT        NOT NULL,
    host           TEXT        NOT NULL,
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, environment_id, resource_id, host)
);
CREATE INDEX delivered_host ON p_domains.delivered (workspace_id, host);
