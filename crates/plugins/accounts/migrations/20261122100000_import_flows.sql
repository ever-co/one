-- An import follows its deploy flow (spec 081): the flow's end finds the import it made.
CREATE INDEX IF NOT EXISTS imports_flow
    ON p_accounts.imports (workspace_id, flow_id) WHERE flow_id IS NOT NULL;
