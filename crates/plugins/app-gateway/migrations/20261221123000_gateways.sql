-- Spec 088 / H67, plan section 1: One's side of the app gateway, the tables of T16 (publishing apps, the
-- policy document and its signing, the link's answers). Each later task adds its own tables.

-- One gateway on a target of a workspace.
CREATE TABLE IF NOT EXISTS p_app_gateway.gateways (
    id                 TEXT        PRIMARY KEY,                      -- gtw_…
    workspace_id       TEXT        NOT NULL,
    target_id          TEXT        NOT NULL,
    form               TEXT        NOT NULL CHECK (form IN ('server', 'worker')),
    -- The public half of the control key that the installation gave One (decision 27), a JWK: the
    -- gateway signs each request of the link with it.
    control_key_jwk    JSONB,
    -- The newest version signed for it, and the newest it said is in force.
    policy_version     BIGINT      NOT NULL DEFAULT 0,
    confirmed_version  BIGINT      NOT NULL DEFAULT 0,
    -- Its last report, and when it came.
    report             JSONB,
    last_seen_at       TIMESTAMPTZ,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    removed_at         TIMESTAMPTZ
);
-- One gateway on a target of a workspace: an app's target names its gateway.
CREATE UNIQUE INDEX IF NOT EXISTS gateways_target
    ON p_app_gateway.gateways (workspace_id, target_id) WHERE removed_at IS NULL;

-- An app in one environment at its gateway: what is in force, and what a newer document asks for.
CREATE TABLE IF NOT EXISTS p_app_gateway.apps (
    gateway_id    TEXT        NOT NULL REFERENCES p_app_gateway.gateways (id),
    app_id        TEXT        NOT NULL,                              -- app_…
    environment   TEXT        NOT NULL,
    resource_id   TEXT,
    host          TEXT        NOT NULL,
    -- The contract's shapes, as the document writes them: where the gateway sends what passes
    -- (`AppUpstream`), the access in force (`Access`), how the app learns who is there (`AppSignIn`),
    -- the paths only the gateway calls, and those a test call may ask.
    route         JSONB       NOT NULL,
    access        JSONB       NOT NULL,
    sign_in       JSONB       NOT NULL,
    closed_paths  JSONB       NOT NULL DEFAULT '[]',
    check_paths   JSONB       NOT NULL DEFAULT '[]',
    -- The rights a person agreed to and their hash; `proposed`: what a newer document asks for and
    -- nobody accepted yet (its rights, their hash, a sentence for each).
    rights        JSONB       NOT NULL DEFAULT '[]',
    rights_hash   TEXT,
    proposed      JSONB,
    -- What One last told the gateway about the app (`AppState`).
    told_state    TEXT,
    -- Withdrawn: out of the document, its host and grants kept until `keep_until`.
    closed_at     TIMESTAMPTZ,
    keep_until    TIMESTAMPTZ,
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (gateway_id, app_id, environment)
);
-- A host is one app's at its gateway, also while a withdrawn app keeps it.
CREATE UNIQUE INDEX IF NOT EXISTS apps_host ON p_app_gateway.apps (gateway_id, host);

-- The workspace's policy keys: the public half and its id only. The private half is in the workspace's
-- secrets backend (H09), under a name made from the id.
CREATE TABLE IF NOT EXISTS p_app_gateway.policy_keys (
    workspace_id  TEXT        NOT NULL,
    kid           TEXT        NOT NULL,                              -- the public half's thumbprint
    public_jwk    JSONB       NOT NULL,
    state         TEXT        NOT NULL CHECK (state IN ('signing', 'retired')),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, kid)
);
CREATE UNIQUE INDEX IF NOT EXISTS policy_keys_signing
    ON p_app_gateway.policy_keys (workspace_id) WHERE state = 'signing';

-- Each signed version of a gateway's document: the head as the exact bytes that were signed (a gateway
-- checks the signature over them), the signature and the key's id. The last 50 are kept.
CREATE TABLE IF NOT EXISTS p_app_gateway.policies (
    gateway_id    TEXT        NOT NULL REFERENCES p_app_gateway.gateways (id),
    version       BIGINT      NOT NULL,
    head          BYTEA       NOT NULL,
    signature     BYTEA       NOT NULL,
    kid           TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    confirmed_at  TIMESTAMPTZ,
    PRIMARY KEY (gateway_id, version)
);

-- The parts that the kept versions name, by digest (`sha256:…`): a part that did not change is kept once.
CREATE TABLE IF NOT EXISTS p_app_gateway.policy_parts (
    gateway_id  TEXT   NOT NULL REFERENCES p_app_gateway.gateways (id),
    digest      TEXT   NOT NULL,
    bytes       BYTEA  NOT NULL,
    PRIMARY KEY (gateway_id, digest)
);

-- The numbers of the reports taken in (S2 section 5, rule 7), kept 24 hours: a number counts once.
CREATE TABLE IF NOT EXISTS p_app_gateway.reports_seen (
    gateway_id  TEXT        NOT NULL REFERENCES p_app_gateway.gateways (id),
    number      BIGINT      NOT NULL,
    seen_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (gateway_id, number)
);
