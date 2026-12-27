-- Spec 014: the Inference control API's tenants and policy layers, caller-scoped
-- (inference-gateway spec §3.2, §4.1, §5). The schema (p_inference_gateway) is created by the
-- migrator.

-- `llm_tenants`: the first PUT of a tenant's policy creates it for that caller.
CREATE TABLE IF NOT EXISTS p_inference_gateway.tenants (
    caller     TEXT        NOT NULL CHECK (char_length(caller) BETWEEN 1 AND 32),
    tenant_id  TEXT        NOT NULL CHECK (char_length(tenant_id) BETWEEN 1 AND 64),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, tenant_id)
);

-- `llm_policies` for the caller-set layers: tenant (scope_id = ''), client, group; versioned.
CREATE TABLE IF NOT EXISTS p_inference_gateway.policies (
    caller     TEXT        NOT NULL,
    tenant_id  TEXT        NOT NULL,
    scope      TEXT        NOT NULL CHECK (scope IN ('tenant', 'client', 'group')),
    scope_id   TEXT        NOT NULL DEFAULT '',
    policy     JSONB       NOT NULL,
    version    BIGINT      NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, tenant_id, scope, scope_id),
    FOREIGN KEY (caller, tenant_id) REFERENCES p_inference_gateway.tenants (caller, tenant_id)
);

-- PS §2A.2's idempotency rules, applied to the Inference API (IG §3.2).
CREATE TABLE IF NOT EXISTS p_inference_gateway.idempotency (
    caller       TEXT        NOT NULL,
    key          TEXT        NOT NULL CHECK (char_length(key) BETWEEN 1 AND 64),
    request_hash TEXT        NOT NULL,
    status       SMALLINT    NOT NULL,
    response     JSONB       NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, key)
);
CREATE INDEX IF NOT EXISTS idempotency_created_at ON p_inference_gateway.idempotency (created_at);
