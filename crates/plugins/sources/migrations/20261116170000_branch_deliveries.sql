-- Branch pushes forwarded per project (spec 033 / H12 decision 7): one `source.branch` per project
-- and host delivery, so a redelivered push forwards nothing twice.
CREATE TABLE IF NOT EXISTS p_sources.branch_deliveries (
    project_id  TEXT        NOT NULL,
    delivery    TEXT        NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, delivery)
);
