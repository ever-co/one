-- Spec 027 / H06 decision 4a: the round trips of the `oidc` gate. A visitor of an app
-- behind it is sent to the team's own issuer; the flow (state hashed, nonce, PKCE verifier, ten
-- minutes, bound to the browser by a cookie) is taken once when the issuer sends them back. It
-- names the host and the path there, never a person: who it was is the issuer's answer.
CREATE TABLE p_sso_oidc.gate_flows (
    state_hash TEXT        PRIMARY KEY,
    host       TEXT        NOT NULL,
    back       TEXT        NOT NULL,
    nonce      TEXT        NOT NULL,
    verifier   TEXT        NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX gate_flows_expires ON p_sso_oidc.gate_flows (expires_at);
