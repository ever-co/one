-- Spec 027 / H06 decision 4a: the one-time codes of the `platform` gate. A person
-- who signed in to One through the console's `/gate` page gets one for the host they go back to;
-- the node serving that host trades it, once and within 60 s, for the host's token. Only its hash
-- is kept. The token itself is never stored: it is sealed by the key ring for its host.
CREATE TABLE p_domains.gate_codes (
    code_hash    TEXT        PRIMARY KEY,
    session_id   TEXT        NOT NULL,
    account_id   TEXT        NOT NULL,
    workspace_id TEXT        NOT NULL,
    host         TEXT        NOT NULL,
    expires_at   TIMESTAMPTZ NOT NULL
);

CREATE INDEX gate_codes_expires ON p_domains.gate_codes (expires_at);
