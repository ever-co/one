-- Debounced host findings (spec 025 / H04 decision 17a).
--
-- p_compute.host_findings   one row per server and probe while the probe does not pass: the
--                           run of readings (count, first and last), whether it counts as a
--                           finding (5 readings over at least 30 s), the last reading's detail.
-- servers.reconcile_program the node's reconcile program (spec H05 starts it); a finding that
--                           counts or clears signals it `checkup`.
-- servers.checkup_at        the last `checkup` sent for the server.
CREATE TABLE p_compute.host_findings (
    server_id  TEXT        NOT NULL,
    probe      TEXT        NOT NULL,
    status     TEXT        NOT NULL,
    readings   INTEGER     NOT NULL,
    first_at   TIMESTAMPTZ NOT NULL,
    last_at    TIMESTAMPTZ NOT NULL,
    counted    BOOLEAN     NOT NULL DEFAULT false,
    detail     JSONB       NOT NULL DEFAULT '{}'::jsonb,
    PRIMARY KEY (server_id, probe)
);

ALTER TABLE p_compute.servers
    ADD COLUMN reconcile_program TEXT,
    ADD COLUMN checkup_at        TIMESTAMPTZ;
