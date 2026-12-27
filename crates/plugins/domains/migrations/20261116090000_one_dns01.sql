-- Spec 027 / H06 decision 8: certificates One issues by DNS-01 through a zone the
-- workspace connected (Q-H06-7: the DNS token never leaves One).
--
-- `acme_accounts`  One's ACME account per directory; its credentials sealed with the key ring.
-- `acme_orders`    one order in flight per workspace and host: the challenge record it waits on
--                  (written through the connection by `domains.dns-sync`, purpose `acme`), how
--                  often it looked, and why the last attempt failed (back-off: 10 minutes).
CREATE TABLE p_domains.acme_accounts (
    directory          TEXT        PRIMARY KEY,
    credentials_sealed TEXT        NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE p_domains.acme_orders (
    id              TEXT        PRIMARY KEY,
    workspace_id    TEXT        NOT NULL,
    host            TEXT        NOT NULL,
    order_url       TEXT,
    challenge_name  TEXT,
    challenge_value TEXT,
    looks           INTEGER     NOT NULL DEFAULT 0,
    next_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_error      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX acme_orders_workspace_host ON p_domains.acme_orders (workspace_id, host);
CREATE INDEX acme_orders_next ON p_domains.acme_orders (next_at);
