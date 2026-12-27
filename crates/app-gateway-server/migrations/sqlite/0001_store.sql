-- The gateway's own store (spec 088, plan section 2). The same names and columns as in `../postgres`, only
-- the types differ. A later file only adds: the release before this one goes on working with it.

-- Numbers that count changes: `keys`.
CREATE TABLE gtw_meta (
    name TEXT PRIMARY KEY NOT NULL,
    number INTEGER NOT NULL
) STRICT;
INSERT INTO gtw_meta (name, number) VALUES ('keys', 0);

-- `sealed` is the private part, sealed by `vault.rs` and bound to the id.
CREATE TABLE gtw_keys (
    id TEXT PRIMARY KEY NOT NULL,
    x TEXT NOT NULL,
    y TEXT NOT NULL,
    sealed BLOB NOT NULL,
    state TEXT NOT NULL,
    since INTEGER NOT NULL
) STRICT;

-- `hash` is the SHA-256 of the cookie's value. The value itself is nowhere.
CREATE TABLE gtw_sessions (
    hash BLOB PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL,
    sid TEXT NOT NULL,
    host TEXT NOT NULL,
    person TEXT NOT NULL,
    about TEXT NOT NULL,
    signed_in_at INTEGER NOT NULL,
    seen_at INTEGER NOT NULL,
    ends_at INTEGER NOT NULL
) STRICT;
CREATE INDEX gtw_sessions_sid ON gtw_sessions (sid);
CREATE INDEX gtw_sessions_person ON gtw_sessions (person);
CREATE INDEX gtw_sessions_ends_at ON gtw_sessions (ends_at);

-- What can be used once, by the hash of its code.
CREATE TABLE gtw_once (
    hash BLOB PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL,
    bound TEXT NOT NULL,
    ends_at INTEGER NOT NULL
) STRICT;
CREATE INDEX gtw_once_ends_at ON gtw_once (ends_at);

-- One row. `kept` is everything but the parts, `parts` names those of this document.
CREATE TABLE gtw_policy (
    one INTEGER PRIMARY KEY NOT NULL CHECK (one = 1),
    revision INTEGER NOT NULL,
    version INTEGER NOT NULL,
    kept TEXT NOT NULL,
    parts TEXT NOT NULL
) STRICT;
CREATE TABLE gtw_policy_parts (
    digest TEXT PRIMARY KEY NOT NULL,
    bytes BLOB NOT NULL
) STRICT;
-- One row: the last document that was refused, and how many since the last good one.
CREATE TABLE gtw_policy_refused (
    one INTEGER PRIMARY KEY NOT NULL CHECK (one = 1),
    after INTEGER NOT NULL,
    reason TEXT NOT NULL,
    path TEXT,
    at INTEGER NOT NULL,
    count INTEGER NOT NULL
) STRICT;

CREATE TABLE gtw_audit (
    number INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    request TEXT NOT NULL,
    who TEXT NOT NULL,
    app TEXT,
    action TEXT NOT NULL,
    target TEXT,
    change TEXT,
    admin_by_group INTEGER NOT NULL
) STRICT;
CREATE INDEX gtw_audit_at ON gtw_audit (at);
CREATE INDEX gtw_audit_who ON gtw_audit (who, at);
CREATE INDEX gtw_audit_app ON gtw_audit (app, at);
CREATE INDEX gtw_audit_action ON gtw_audit (action, at);
