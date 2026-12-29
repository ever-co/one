-- An install reserves both the immutable gateway id and its workspace target
-- before the agent can be asked to change anything. Only public identifiers
-- and key fingerprints belong here. The gateway holds the claim and recovery.
CREATE TABLE p_app_gateway.node_installations (
    gateway_id       TEXT PRIMARY KEY,
    workspace_id     TEXT NOT NULL,
    target_id        TEXT NOT NULL,
    home_host        TEXT NOT NULL,
    owner            TEXT NOT NULL,
    digest           TEXT NOT NULL,
    policy_kid       TEXT NOT NULL,
    control_kid      TEXT,
    initial_version  BIGINT CHECK (initial_version > 0),
    installed_at     TIMESTAMPTZ,
    ready            BOOLEAN NOT NULL DEFAULT false,
    waiting          JSONB,
    UNIQUE (workspace_id, target_id),
    CHECK (initial_version IS NULL OR control_kid IS NOT NULL),
    CHECK (installed_at IS NULL OR initial_version IS NOT NULL),
    CHECK (NOT ready OR (installed_at IS NOT NULL AND waiting IS NULL))
);

-- A gateway row must exist to authenticate its link and sign its first,
-- empty policy. Do not let an ordinary publisher put any app on that row
-- until the gateway has claimed its administrator and passed the checks.
CREATE FUNCTION p_app_gateway.require_node_installation() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM p_app_gateway.node_installations
        WHERE gateway_id = NEW.gateway_id AND NOT ready
    ) THEN
        RAISE EXCEPTION 'gateway_not_ready' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER require_node_installation
    BEFORE INSERT OR UPDATE OF gateway_id ON p_app_gateway.apps
    FOR EACH ROW EXECUTE FUNCTION p_app_gateway.require_node_installation();
