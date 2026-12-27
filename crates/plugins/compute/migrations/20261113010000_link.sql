-- The node link (spec 025 / H04): what a node's agent says in `hello` and how it is connected.
--
-- `facts`         the node's facts (decision 17): kernel, distribution, cgroup version, engine,
--                 CPU, memory, disks, addresses, GPU, virtualization. Bounded by the writer
--                 (32 KiB). `info` keeps the heartbeat's small set, which older agents send.
-- `agent_version` the agent's version, from `hello`.
-- `link_mode`     `ws` or `long-poll` while a link is up; NULL when there is none. Not a CHECK:
--                 later specs add modes (hosting conventions, "shared contracts grow additively").
-- `link_at`       when the link last came up or went down.
ALTER TABLE p_compute.servers
    ADD COLUMN facts         JSONB NOT NULL DEFAULT '{}',
    ADD COLUMN agent_version TEXT,
    ADD COLUMN link_mode     TEXT,
    ADD COLUMN link_at       TIMESTAMPTZ;
