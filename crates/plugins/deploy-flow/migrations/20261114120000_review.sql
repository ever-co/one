-- One-flow Git deploy, idempotency keys and the creator's credential (spec 083 / H62). Expand only.
--
-- An idempotency key answers the flow its create or its retry started, for 30 days, only to
-- the account that sent it and only for the same request. A key is its caller's own: another
-- account's use of the same key neither answers nor blocks it. A retry's key is a key of its own: it
-- never replaces the create's, so a client that lost the create's answer still replays it. Keys
-- move from the flow row to their own table; the row's columns stay (no longer written; the prune
-- empties the key) until a contract migration drops them.
CREATE TABLE IF NOT EXISTS p_deploy_flow.idempotency_keys (
    workspace_id  TEXT        NOT NULL,
    key           TEXT        NOT NULL CHECK (char_length(key) BETWEEN 1 AND 255),
    flow_id       TEXT        NOT NULL REFERENCES p_deploy_flow.flows (id) ON DELETE CASCADE,
    request_hash  TEXT        NOT NULL,                  -- sha-256 of the request (names, never a value)
    caller        TEXT        NOT NULL,                  -- the account that sent it
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, caller, key)
);
CREATE INDEX IF NOT EXISTS idempotency_keys_created
    ON p_deploy_flow.idempotency_keys (created_at);

INSERT INTO p_deploy_flow.idempotency_keys (workspace_id, key, flow_id, request_hash, caller, created_at)
SELECT workspace_id, idempotency_key, id, COALESCE(request_hash, ''), created_by, created_at
  FROM p_deploy_flow.flows
 WHERE idempotency_key IS NOT NULL AND char_length(idempotency_key) BETWEEN 1 AND 255
ON CONFLICT (workspace_id, caller, key) DO NOTHING;

-- The credential that created the flow, `{ "kind": "api_key" | "session", "id": … }`
-- (an id, never a secret). The program acts as a run on the creator's behalf, bounded by what
-- they held at create; when this key is revoked or this session ends, its next step is refused.
ALTER TABLE p_deploy_flow.flows ADD COLUMN IF NOT EXISTS credential JSONB;
