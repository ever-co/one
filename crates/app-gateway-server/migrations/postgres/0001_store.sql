-- The gateway's own store (spec 088, plan section 2). The same names and columns as in `../sqlite`, only
-- the types differ. A later file only adds: the release before this one goes on working with it.

-- Numbers that count changes: `keys`.
CREATE TABLE gtw_meta (
    name TEXT PRIMARY KEY NOT NULL,
    number BIGINT NOT NULL
);
INSERT INTO gtw_meta (name, number) VALUES ('keys', 0);

-- `sealed` is the private part, sealed by `vault.rs` and bound to the id.
CREATE TABLE gtw_keys (
    id TEXT PRIMARY KEY NOT NULL,
    x TEXT NOT NULL,
    y TEXT NOT NULL,
    sealed BYTEA NOT NULL,
    state TEXT NOT NULL,
    since BIGINT NOT NULL
);

-- `hash` is the SHA-256 of the cookie's value. The value itself is nowhere.
CREATE TABLE gtw_sessions (
    hash BYTEA PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL,
    sid TEXT NOT NULL,
    host TEXT NOT NULL,
    person TEXT NOT NULL,
    about TEXT NOT NULL,
    signed_in_at BIGINT NOT NULL,
    seen_at BIGINT NOT NULL,
    ends_at BIGINT NOT NULL
);
CREATE INDEX gtw_sessions_sid ON gtw_sessions (sid);
CREATE INDEX gtw_sessions_person ON gtw_sessions (person);
CREATE INDEX gtw_sessions_ends_at ON gtw_sessions (ends_at);

-- What can be used once, by the hash of its code.
CREATE TABLE gtw_once (
    hash BYTEA PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL,
    bound TEXT NOT NULL,
    ends_at BIGINT NOT NULL
);
CREATE INDEX gtw_once_ends_at ON gtw_once (ends_at);

-- One row. `kept` is everything but the parts, `parts` names those of this document.
CREATE TABLE gtw_policy (
    one BIGINT PRIMARY KEY NOT NULL CHECK (one = 1),
    revision BIGINT NOT NULL,
    version BIGINT NOT NULL,
    kept TEXT NOT NULL,
    parts TEXT NOT NULL
);
CREATE TABLE gtw_policy_parts (
    digest TEXT PRIMARY KEY NOT NULL,
    bytes BYTEA NOT NULL
);
-- One row: the last document that was refused, and how many since the last good one.
CREATE TABLE gtw_policy_refused (
    one BIGINT PRIMARY KEY NOT NULL CHECK (one = 1),
    after BIGINT NOT NULL,
    reason TEXT NOT NULL,
    path TEXT,
    at BIGINT NOT NULL,
    count BIGINT NOT NULL
);

CREATE TABLE gtw_audit (
    number BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at BIGINT NOT NULL,
    request TEXT NOT NULL,
    who TEXT NOT NULL,
    app TEXT,
    action TEXT NOT NULL,
    target TEXT,
    change TEXT,
    admin_by_group BOOLEAN NOT NULL
);
CREATE INDEX gtw_audit_at ON gtw_audit (at);
CREATE INDEX gtw_audit_who ON gtw_audit (who, at);
CREATE INDEX gtw_audit_app ON gtw_audit (app, at);
CREATE INDEX gtw_audit_action ON gtw_audit (action, at);
