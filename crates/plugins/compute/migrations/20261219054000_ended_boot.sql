-- The last agent process of a server that said goodbye (spec 025 decision 11). A request of it that
-- is still on its way then, a heartbeat, does not take the server back from the next process.
ALTER TABLE p_compute.servers ADD COLUMN ended_boot_id TEXT;
