-- Spec 027 / H06 decision 10a: the certificates One keeps for the hosts its nodes serve, so a
-- replaced or reinstalled node, or another node serving the same host, serves them again without
-- a new ACME order. The chain is kept in clear; the key is sealed with the installation's key ring
-- (a `sealed_columns` entry, associated data `domains:certificate:{workspace_id}:{host}:{source}`).
-- One row per workspace, host and source: the longest-lasting certificate is kept.
--
-- `source`  `node-acme` (obtained by a node's edge, HTTP-01 or TLS-ALPN-01); `one-dns01`,
--           `installation-wildcard` and `uploaded` come later (DNS-01 in One, spec 10b, 9).
-- `trust_scope`  `installation` certificates go to the platform's own nodes only (spec 10b).
CREATE TABLE p_domains.certificates (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    host         TEXT        NOT NULL,
    source       TEXT        NOT NULL
        CHECK (source IN ('node-acme', 'one-dns01', 'installation-wildcard', 'uploaded')),
    status       TEXT        NOT NULL DEFAULT 'issued',
    not_after    TIMESTAMPTZ NOT NULL,
    issuer       TEXT,
    chain_pem    TEXT        NOT NULL,
    key_sealed   TEXT        NOT NULL,
    trust_scope  TEXT        NOT NULL DEFAULT 'workspace'
        CHECK (trust_scope IN ('workspace', 'installation')),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX certificates_workspace_host_source
    ON p_domains.certificates (workspace_id, host, source);
