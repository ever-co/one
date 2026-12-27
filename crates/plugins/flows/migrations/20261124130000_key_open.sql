-- Whether a private key block is open after a step attempt's last log write (spec 082 / H61):
-- a step that prints a key line by line, across its start
-- and its polls in any process, has every line inside the block dropped until its `-----END` line;
-- each line is filtered on its own, and the body lines have no shape of their own.
ALTER TABLE p_flows.run_steps ADD COLUMN IF NOT EXISTS key_open BOOLEAN NOT NULL DEFAULT false;
