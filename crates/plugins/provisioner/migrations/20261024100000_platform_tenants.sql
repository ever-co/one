-- Spec 014: tenants, quotas and target policy of the Provisioner API, caller-scoped
-- (provisioning spec §2A.1, §2B, §2C, §9.2). The schema (p_provisioner) is created by the migrator.

-- A tenant is (caller, tenant_id): the same id under two callers is two tenants.
CREATE TABLE IF NOT EXISTS p_provisioner.tenants (
    caller     TEXT        NOT NULL CHECK (char_length(caller) BETWEEN 1 AND 32),
    tenant_id  TEXT        NOT NULL CHECK (char_length(tenant_id) BETWEEN 1 AND 64),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, tenant_id)
);

-- PS §9.2 `TenantQuota`; one row per tenant, written with the tenant.
CREATE TABLE IF NOT EXISTS p_provisioner.tenant_quotas (
    caller                      TEXT          NOT NULL,
    tenant_id                   TEXT          NOT NULL,
    max_machines                INTEGER       NOT NULL CHECK (max_machines >= 0),
    max_running                 INTEGER       NOT NULL CHECK (max_running >= 0),
    max_vcpu                    INTEGER       NOT NULL CHECK (max_vcpu >= 0),
    max_concurrent_provisioning INTEGER       NOT NULL CHECK (max_concurrent_provisioning >= 0),
    max_machine_eur_month       NUMERIC(12,2) CHECK (max_machine_eur_month >= 0),
    direct_ssh                  BOOLEAN       NOT NULL DEFAULT false,
    version                     BIGINT        NOT NULL,
    updated_at                  TIMESTAMPTZ   NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, tenant_id),
    FOREIGN KEY (caller, tenant_id) REFERENCES p_provisioner.tenants (caller, tenant_id)
);

-- PS §2C target policy: the tenant layer (client_id = '') and client layers, versioned.
CREATE TABLE IF NOT EXISTS p_provisioner.target_policies (
    caller     TEXT        NOT NULL,
    tenant_id  TEXT        NOT NULL,
    client_id  TEXT        NOT NULL DEFAULT '',
    policy     JSONB       NOT NULL,
    version    BIGINT      NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, tenant_id, client_id),
    FOREIGN KEY (caller, tenant_id) REFERENCES p_provisioner.tenants (caller, tenant_id)
);

-- PS §2A.2: (caller, Idempotency-Key) → request hash and the stored outcome, kept 30 days. The
-- write-only enrollment token is part of the hash, never of a stored row.
CREATE TABLE IF NOT EXISTS p_provisioner.idempotency (
    caller       TEXT        NOT NULL,
    key          TEXT        NOT NULL CHECK (char_length(key) BETWEEN 1 AND 64),
    request_hash TEXT        NOT NULL,
    status       SMALLINT    NOT NULL,
    response     JSONB       NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, key)
);
CREATE INDEX IF NOT EXISTS idempotency_created_at ON p_provisioner.idempotency (created_at);
