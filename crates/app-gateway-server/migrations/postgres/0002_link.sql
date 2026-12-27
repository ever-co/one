-- The link to the control plane (spec 088 T15, plan section 3). It only adds, so the release before this one
-- goes on working with it. The same names and columns as in `../sqlite`, only the types differ.

-- One row: the gateway's control key (L3). `sealed` is the private part, sealed by `vault.rs` at
-- `control/<id>`; only the public point and the id ever leave the gateway.
CREATE TABLE gtw_control (
    one BIGINT PRIMARY KEY NOT NULL CHECK (one = 1),
    id TEXT NOT NULL,
    x TEXT NOT NULL,
    y TEXT NOT NULL,
    sealed BYTEA NOT NULL,
    since BIGINT NOT NULL
);

-- The reports of the last day (S2 section 5, rule 7), by their number. `gtw_meta.reports` is the last
-- number given, so a number is never given twice, also after a restart.
CREATE TABLE gtw_reports (
    number BIGINT PRIMARY KEY NOT NULL,
    at BIGINT NOT NULL,
    body TEXT NOT NULL
);
CREATE INDEX gtw_reports_at ON gtw_reports (at);
INSERT INTO gtw_meta (name, number) VALUES ('reports', 0);
