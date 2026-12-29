-- The applied edge state contains expanded hosts and authentication rules.
-- It cannot recover an exact workload route definition. Bind its original hashes
-- to the acknowledged generation. Older scopes stay unknown until re-applied.
ALTER TABLE p_target_node.edge_scopes ADD COLUMN route_receipt JSONB;
