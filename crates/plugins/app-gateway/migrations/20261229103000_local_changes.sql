-- Gateway id, workspace and target stay bound together through key rotation.
-- A different gateway has its own counter, never a continuation by number.
CREATE UNIQUE INDEX IF NOT EXISTS gateway_enrollment
    ON p_app_gateway.gateways (id, workspace_id, target_id);

CREATE TABLE IF NOT EXISTS p_app_gateway.local_changes (
    gateway_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    target_id TEXT NOT NULL,
    number BIGINT NOT NULL CHECK (number > 0),
    change_id TEXT NOT NULL,
    control_kid TEXT NOT NULL,
    entry JSONB NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (gateway_id, number),
    UNIQUE (gateway_id, change_id),
    FOREIGN KEY (gateway_id, workspace_id, target_id)
        REFERENCES p_app_gateway.gateways (id, workspace_id, target_id)
);
CREATE INDEX IF NOT EXISTS local_changes_target
    ON p_app_gateway.local_changes (workspace_id, target_id, gateway_id);

-- A routine write, including the removal of an enrollment, must never
-- erase the tail of a history and silently restore access.
CREATE FUNCTION p_app_gateway.keep_local_change() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'immutable_gateway_history' USING ERRCODE = '23514';
END;
$$;

CREATE TRIGGER keep_local_change
    BEFORE UPDATE OR DELETE ON p_app_gateway.local_changes
    FOR EACH ROW EXECUTE FUNCTION p_app_gateway.keep_local_change();
