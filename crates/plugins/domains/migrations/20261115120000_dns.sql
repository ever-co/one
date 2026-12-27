-- Spec 027 / H06 decisions 14, 14a: automatic DNS is opt-in. A workspace connects a DNS
-- provider for one zone (the token sealed with the installation's key ring, associated data
-- `domains:dns-provider:{workspace_id}:{id}`), and One writes and removes only the records it
-- manages there, each tagged `ever-managed=<managed record id>` at the provider.
CREATE TABLE p_domains.dns_providers (
    id           TEXT        PRIMARY KEY,
    workspace_id TEXT        NOT NULL,
    -- The `dns` writer (`fake`, or a DNS provider).
    provider     TEXT        NOT NULL,
    -- The zone's apex, lowercased.
    zone         TEXT        NOT NULL,
    token_sealed TEXT        NOT NULL,
    -- `failing` while the provider refuses the token or does not answer (`last_error` says which).
    status       TEXT        NOT NULL DEFAULT 'connected' CHECK (status IN ('connected', 'failing')),
    last_error   TEXT,
    synced_at    TIMESTAMPTZ,
    created_by   TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX dns_providers_workspace_zone ON p_domains.dns_providers (workspace_id, zone);

-- The records One wants in a connected zone, and what became of each. `id` is the ownership tag's
-- value: `<dns_providers.id>-<ulid>`, so a sync recognises its own records and nobody else's.
--
-- `purpose`  what wants the record: `verification` (a domain's challenge), and later `address`,
--            `acme`.
-- `wanted`   false once nothing wants it: the next sync removes it at the provider, then the row.
-- `state`    `pending` (to write), `written`, `conflict` (a foreign record of the name stands in
--            the way: `foreign_value`; written only after a person confirmed the replacement,
--            `replace_confirmed_by`, audited), `failed` (`last_error`).
CREATE TABLE p_domains.managed_records (
    id                   TEXT        PRIMARY KEY,
    dns_provider_id      TEXT        NOT NULL
        REFERENCES p_domains.dns_providers (id) ON DELETE CASCADE,
    workspace_id         TEXT        NOT NULL,
    name                 TEXT        NOT NULL,
    type                 TEXT        NOT NULL CHECK (type IN ('A', 'AAAA', 'CNAME', 'TXT')),
    value                TEXT        NOT NULL,
    ttl                  INTEGER     NOT NULL DEFAULT 300,
    purpose              TEXT        NOT NULL,
    wanted               BOOLEAN     NOT NULL DEFAULT true,
    state                TEXT        NOT NULL DEFAULT 'pending'
        CHECK (state IN ('pending', 'written', 'conflict', 'failed')),
    provider_ref         TEXT,
    foreign_value        TEXT,
    replace_confirmed_by TEXT,
    replace_confirmed_at TIMESTAMPTZ,
    last_error           TEXT,
    created_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX managed_records_value
    ON p_domains.managed_records (dns_provider_id, name, type, value);
